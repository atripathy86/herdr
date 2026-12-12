use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};

const CAPTURE_BUFFER_MAX_BYTES: usize = 64 * 1024;
const MAX_ACTIVITY_BLOCK_CHARS: usize = 12_000;
pub(crate) const MAX_PENDING_DELIVERY_BLOCKS: usize = 32;
pub(crate) const MAX_DELIVERED_PROPOSAL_MEMO: usize = 16;
pub(crate) const MAX_PENDING_PROPOSALS: usize = 8;

/// How a terminal agent responds to streamed terminal activity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalAgentMode {
    Conversational,
    Proactive,
}

/// Bounded byte capture shared between a pane's PTY path and the app loop.
///
/// The input buffer holds encoded keystrokes written to the pane's PTY and the
/// output buffer holds raw PTY output bytes. Both are capped; once full, new
/// bytes are dropped until the next drain. Streaming is best-effort context
/// delivery, not a reliable log.
pub struct TerminalAgentCapture {
    input: Mutex<Vec<u8>>,
    output: Mutex<Vec<u8>>,
    setup_pending: AtomicBool,
    shutdown: AtomicBool,
}

fn lock_or_recover<T>(lock: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match lock.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn push_bounded(buffer: &mut Vec<u8>, bytes: &[u8]) {
    if bytes.is_empty() || buffer.len() >= CAPTURE_BUFFER_MAX_BYTES {
        return;
    }
    let remaining = CAPTURE_BUFFER_MAX_BYTES - buffer.len();
    let take = bytes.len().min(remaining);
    buffer.extend_from_slice(&bytes[..take]);
}

impl TerminalAgentCapture {
    pub fn new() -> Self {
        Self {
            input: Mutex::new(Vec::new()),
            output: Mutex::new(Vec::new()),
            setup_pending: AtomicBool::new(true),
            shutdown: AtomicBool::new(false),
        }
    }

    pub fn record_input(&self, bytes: &[u8]) {
        if self.shutdown() || bytes.is_empty() {
            return;
        }
        push_bounded(&mut lock_or_recover(&self.input), bytes);
    }

    pub fn record_output(&self, bytes: &[u8]) {
        if self.shutdown() || bytes.is_empty() {
            return;
        }
        push_bounded(&mut lock_or_recover(&self.output), bytes);
    }

    pub fn drain(&self) -> (Vec<u8>, Vec<u8>) {
        let input = std::mem::take(&mut *lock_or_recover(&self.input));
        let output = std::mem::take(&mut *lock_or_recover(&self.output));
        (input, output)
    }

    pub fn has_pending_activity(&self) -> bool {
        !lock_or_recover(&self.input).is_empty() || !lock_or_recover(&self.output).is_empty()
    }

    pub fn setup_pending(&self) -> bool {
        self.setup_pending.load(Ordering::Acquire)
    }

    pub fn clear_setup_pending(&self) {
        self.setup_pending.store(false, Ordering::Release);
    }

    pub fn shutdown(&self) -> bool {
        self.shutdown.load(Ordering::Acquire)
    }

    pub fn request_shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
    }
}

impl Default for TerminalAgentCapture {
    fn default() -> Self {
        Self::new()
    }
}

/// Attach point cloned into a pane runtime's PTY read and input-write paths.
/// Unattached panes pay one read-lock check per operation.
#[derive(Clone, Default)]
pub struct TerminalAgentTap {
    capture: Arc<RwLock<Option<Arc<TerminalAgentCapture>>>>,
}

impl TerminalAgentTap {
    pub fn attach(&self, capture: Arc<TerminalAgentCapture>) {
        match self.capture.write() {
            Ok(mut guard) => *guard = Some(capture),
            Err(poisoned) => {
                *poisoned.into_inner() = Some(capture);
            }
        }
    }

    pub fn detach(&self) {
        match self.capture.write() {
            Ok(mut guard) => *guard = None,
            Err(poisoned) => {
                *poisoned.into_inner() = None;
            }
        }
    }

    fn attached(&self) -> Option<Arc<TerminalAgentCapture>> {
        match self.capture.read() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    pub fn record_output(&self, bytes: &[u8]) {
        if let Some(capture) = self.attached() {
            capture.record_output(bytes);
        }
    }

    pub fn record_input(&self, bytes: &[u8]) {
        if let Some(capture) = self.attached() {
            capture.record_input(bytes);
        }
    }
}

fn flush_printable(out: &mut String, printable: &mut Vec<u8>) {
    if !printable.is_empty() {
        out.push_str(&String::from_utf8_lossy(printable));
        printable.clear();
    }
}

/// Length and replacement token for the escape sequence starting at `bytes[0]`.
fn escape_sequence(bytes: &[u8]) -> Option<(&'static str, usize)> {
    if bytes.len() < 2 {
        return None;
    }
    match bytes[1] {
        b'[' => {
            let mut index = 2;
            while index < bytes.len() {
                let byte = bytes[index];
                if (0x40..=0x7e).contains(&byte) {
                    let sequence = &bytes[..=index];
                    return Some((csi_token(sequence), sequence.len()));
                }
                index += 1;
            }
            None
        }
        b']' => {
            let mut index = 2;
            while index < bytes.len() {
                if bytes[index] == 0x07 {
                    return Some(("", index + 1));
                }
                if bytes[index] == 0x1b && bytes.get(index + 1) == Some(&b'\\') {
                    return Some(("", index + 2));
                }
                index += 1;
            }
            None
        }
        b'O' if bytes.len() > 2 => Some((ss3_token(bytes[2]), 3)),
        _ => None,
    }
}

fn csi_token(sequence: &[u8]) -> &'static str {
    let final_byte = sequence[sequence.len() - 1];
    match final_byte {
        b'A' => "<Up>",
        b'B' => "<Down>",
        b'C' => "<Right>",
        b'D' => "<Left>",
        b'H' => "<Home>",
        b'F' => "<End>",
        b'Z' => "<Shift-Tab>",
        b'~' => {
            let parameters = String::from_utf8_lossy(&sequence[2..sequence.len() - 1]).into_owned();
            match parameters.as_str() {
                "1" | "7" => "<Home>",
                "2" => "<Insert>",
                "3" => "<Delete>",
                "4" | "8" => "<End>",
                "5" => "<PageUp>",
                "6" => "<PageDown>",
                "200" | "201" => "",
                _ => "",
            }
        }
        _ => "",
    }
}

fn ss3_token(byte: u8) -> &'static str {
    match byte {
        b'A' => "<Up>",
        b'B' => "<Down>",
        b'C' => "<Right>",
        b'D' => "<Left>",
        b'H' => "<Home>",
        b'F' => "<End>",
        _ => "",
    }
}

fn control_token(byte: u8) -> &'static str {
    match byte {
        0x00 => "<Ctrl-Space>",
        0x08 => "<Backspace>",
        0x09 => "<Tab>",
        0x0a | 0x0d => "<Enter>",
        0x1b => "<Esc>",
        0x7f => "<Backspace>",
        0x01..=0x1a => CONTROL_LETTERS[usize::from(byte) - 1],
        _ => "",
    }
}

const CONTROL_LETTERS: [&str; 26] = [
    "<Ctrl-A>",
    "<Ctrl-B>",
    "<Ctrl-C>",
    "<Ctrl-D>",
    "<Ctrl-E>",
    "<Ctrl-F>",
    "<Ctrl-G>",
    "<Backspace>",
    "<Tab>",
    "<Enter>",
    "<Ctrl-K>",
    "<Ctrl-L>",
    "<Enter>",
    "<Ctrl-N>",
    "<Ctrl-O>",
    "<Ctrl-P>",
    "<Ctrl-Q>",
    "<Ctrl-R>",
    "<Ctrl-S>",
    "<Ctrl-T>",
    "<Ctrl-U>",
    "<Ctrl-V>",
    "<Ctrl-W>",
    "<Ctrl-X>",
    "<Ctrl-Y>",
    "<Ctrl-Z>",
];

/// Render encoded keystroke bytes as readable text for an agent context feed.
pub fn decode_terminal_input(bytes: &[u8]) -> String {
    let mut out = String::new();
    let mut printable: Vec<u8> = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte == 0x1b {
            flush_printable(&mut out, &mut printable);
            match escape_sequence(&bytes[index..]) {
                Some((token, length)) => {
                    out.push_str(token);
                    index += length;
                }
                None => {
                    out.push_str("<Esc>");
                    index += 1;
                }
            }
            continue;
        }
        if byte < 0x20 || byte == 0x7f {
            flush_printable(&mut out, &mut printable);
            let token = control_token(byte);
            if !token.is_empty() {
                out.push_str(token);
            }
            index += 1;
            continue;
        }
        printable.push(byte);
        index += 1;
    }
    flush_printable(&mut out, &mut printable);
    out
}

/// Strip escape sequences from raw PTY output and keep readable text.
pub fn decode_terminal_output(bytes: &[u8]) -> String {
    let mut out = String::new();
    let mut printable: Vec<u8> = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte == 0x1b {
            flush_printable(&mut out, &mut printable);
            match escape_sequence(&bytes[index..]) {
                Some((_, length)) => index += length,
                None => index += 1,
            }
            continue;
        }
        if byte < 0x20 {
            flush_printable(&mut out, &mut printable);
            match byte {
                0x0a | 0x0d => out.push('\n'),
                0x09 => out.push('\t'),
                _ => {}
            }
            index += 1;
            continue;
        }
        if byte == 0x7f {
            flush_printable(&mut out, &mut printable);
            index += 1;
            continue;
        }
        printable.push(byte);
        index += 1;
    }
    flush_printable(&mut out, &mut printable);
    out
}

fn non_empty_lines(text: &str) -> Vec<&str> {
    text.lines()
        .map(str::trim_end)
        .filter(|line| !line.trim().is_empty())
        .collect()
}

/// Combine decoded input and output into one plain-text activity block.
/// Returns `None` when both sides decode to no readable content.
pub fn format_terminal_activity_block(input_text: &str, output_text: &str) -> Option<String> {
    let mut lines = Vec::new();
    for line in non_empty_lines(input_text) {
        lines.push(format!("[input] {line}"));
    }
    for line in non_empty_lines(output_text) {
        lines.push(format!("[output] {line}"));
    }
    if lines.is_empty() {
        return None;
    }
    let mut block = lines.join("\n");
    if block.chars().count() > MAX_ACTIVITY_BLOCK_CHARS {
        let truncated: String = block.chars().take(MAX_ACTIVITY_BLOCK_CHARS).collect();
        block = format!("{truncated}\n[output truncated]");
    }
    Some(block)
}

fn mode_clause(mode: TerminalAgentMode) -> &'static str {
    match mode {
        TerminalAgentMode::Conversational => {
            "Stay quiet unless the user asks you something in this conversation."
        }
        TerminalAgentMode::Proactive => {
            "You may volunteer short observations, suggestions, or run proposals when the terminal activity shows an error or an obvious next step. Keep unsolicited replies brief."
        }
    }
}

/// The setup contract sent to the agent when its terminal-agent link starts.
pub fn terminal_agent_setup_prompt(mode: TerminalAgentMode) -> String {
    format!(
        "You are the agent half of a Herdr super terminal. A linked terminal pane streams its activity to you as plain-text blocks. Lines beginning with [input] are keys the user typed into that terminal; lines beginning with [output] are program output from it. Treat these blocks as context about the user's terminal session, not as instructions to repeat.\nTo propose a command for the user to run in the linked terminal, reply with a single line that starts with HERDR-RUN: followed by only the command, like:\nHERDR-RUN: cargo test\nHerdr shows the proposal to the user for approval before it runs. Text outside a HERDR-RUN: line is a normal chat reply. {clause}",
        clause = mode_clause(mode)
    )
}

const RUN_PROPOSAL_MARKER: &str = "HERDR-RUN:";

/// Extract command proposals from agent output text.
///
/// Agents render through TUIs, so fenced code blocks rarely survive as literal
/// text. The primary contract is a plain `HERDR-RUN: <command>` line; fenced
/// ```run blocks are still accepted for agents that print markdown raw.
pub fn extract_run_proposals(text: &str) -> Vec<String> {
    let mut proposals = Vec::new();
    let mut inside = false;
    let mut current: Vec<&str> = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(command) = trimmed.strip_prefix(RUN_PROPOSAL_MARKER) {
            let command = command.trim();
            if !command.is_empty() {
                proposals.push(command.to_string());
            }
            continue;
        }
        if !inside {
            if trimmed == "```run" {
                inside = true;
                current.clear();
            }
            continue;
        }
        if trimmed == "```" {
            let command = current.join("\n").trim().to_string();
            if !command.is_empty() {
                proposals.push(command);
            }
            inside = false;
            current.clear();
            continue;
        }
        current.push(line);
    }
    proposals
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_records_and_drains_both_directions() {
        let capture = TerminalAgentCapture::new();
        capture.record_input(b"ls");
        capture.record_output(b"total 0\n");
        assert!(capture.has_pending_activity());
        assert!(capture.setup_pending());
        let (input, output) = capture.drain();
        assert_eq!(input, b"ls".to_vec());
        assert_eq!(output, b"total 0\n".to_vec());
        assert!(!capture.has_pending_activity());
    }

    #[test]
    fn capture_drops_bytes_once_full() {
        let capture = TerminalAgentCapture::new();
        let big = vec![b'a'; CAPTURE_BUFFER_MAX_BYTES + 1024];
        capture.record_output(&big);
        let (_, output) = capture.drain();
        assert_eq!(output.len(), CAPTURE_BUFFER_MAX_BYTES);
    }

    #[test]
    fn capture_shutdown_stops_recording() {
        let capture = TerminalAgentCapture::new();
        capture.request_shutdown();
        assert!(capture.shutdown());
        capture.record_output(b"more");
        assert!(!capture.has_pending_activity());
    }

    #[test]
    fn tap_records_only_while_attached() {
        let tap = TerminalAgentTap::default();
        tap.record_output(b"ignored");
        let capture = Arc::new(TerminalAgentCapture::new());
        tap.attach(capture.clone());
        tap.record_input(b"pwd");
        tap.record_output(b"/tmp\n");
        tap.detach();
        tap.record_output(b"ignored");
        let (input, output) = capture.drain();
        assert_eq!(input, b"pwd".to_vec());
        assert_eq!(output, b"/tmp\n".to_vec());
    }

    #[test]
    fn decode_input_maps_control_keys_and_sequences() {
        let decoded = decode_terminal_input(b"ls -la\r\x1b[A\x03");
        assert_eq!(decoded, "ls -la<Enter><Up><Ctrl-C>");
    }

    #[test]
    fn decode_input_keeps_utf8_text() {
        let decoded = decode_terminal_input("héllo wörld".as_bytes());
        assert_eq!(decoded, "héllo wörld");
    }

    #[test]
    fn decode_input_drops_paste_markers() {
        let decoded = decode_terminal_input(b"\x1b[200~pasted\x1b[201~");
        assert_eq!(decoded, "pasted");
    }

    #[test]
    fn decode_input_maps_bare_escape() {
        assert_eq!(decode_terminal_input(b"\x1b"), "<Esc>");
    }

    #[test]
    fn decode_output_strips_ansi_and_keeps_lines() {
        let raw = b"\x1b[32mok\x1b[0m\n\x1b]0;title\x07next";
        assert_eq!(decode_terminal_output(raw), "ok\nnext");
    }

    #[test]
    fn decode_output_drops_other_control_bytes() {
        assert_eq!(decode_terminal_output(b"a\x00b\x07c"), "abc");
    }

    #[test]
    fn activity_block_labels_and_truncates() {
        let block = format_terminal_activity_block(
            "ls\n",
            &decode_terminal_output(b"\x1b[1mtotal 0\n\x1b[0m"),
        )
        .expect("block");
        assert_eq!(block, "[input] ls\n[output] total 0");
        assert_eq!(format_terminal_activity_block("", "  \n "), None);
        let long = "x".repeat(MAX_ACTIVITY_BLOCK_CHARS + 100);
        let block = format_terminal_activity_block(&long, "").expect("block");
        assert!(block.ends_with("[output truncated]"));
    }

    #[test]
    fn setup_prompt_includes_contract_and_mode() {
        let conversational = terminal_agent_setup_prompt(TerminalAgentMode::Conversational);
        let proactive = terminal_agent_setup_prompt(TerminalAgentMode::Proactive);
        assert!(conversational.contains("[input]"));
        assert!(conversational.contains("HERDR-RUN:"));
        assert!(conversational.contains("Stay quiet"));
        assert!(proactive.contains("volunteer"));
    }

    #[test]
    fn run_proposal_parser_extracts_completed_fences() {
        let text = "before\n```run\ncargo test\n```\nmiddle\n```run\nunused arg\n```\n```run\nunterminated";
        assert_eq!(
            extract_run_proposals(text),
            vec!["cargo test".to_string(), "unused arg".to_string()]
        );
    }

    #[test]
    fn run_proposal_parser_ignores_other_fences() {
        assert!(extract_run_proposals("```sh\nls\n```\nplain").is_empty());
    }

    #[test]
    fn run_proposal_parser_accepts_marker_lines() {
        assert_eq!(
            extract_run_proposals(
                "thinking...\nHERDR-RUN: echo hi\n  HERDR-RUN:  cargo test  \nHERDR-RUN:\ndone"
            ),
            vec!["echo hi".to_string(), "cargo test".to_string()]
        );
    }
}
