use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;

use crate::api::schema::{ResponseResult, TerminalAgentRespondParams, TerminalAgentStartParams};
use crate::events::AppEvent;
use crate::layout::PaneId;
use crate::terminal::agent_link::{
    extract_run_proposals, format_terminal_activity_block, terminal_agent_setup_prompt,
    TerminalAgentCapture, TerminalAgentMode, MAX_DELIVERED_PROPOSAL_MEMO,
    MAX_PENDING_DELIVERY_BLOCKS, MAX_PENDING_PROPOSALS,
};
use crate::terminal::TerminalId;

use super::api::responses::{encode_error, encode_error_body, encode_success};
use super::App;

const FLUSH_INTERVAL: Duration = Duration::from_millis(500);
const SETUP_GIVE_UP_AFTER_TICKS: u32 = 120;
const TERMINAL_AGENT_PROMPT_SUBMIT_DELAY: Duration = Duration::from_millis(300);
const MAX_BLOCKS_PER_PUMP: usize = 2;
const AGENT_READ_SNAPSHOT_LINES: usize = 200;
const MAX_AGENT_NAME_ATTEMPTS: u64 = 1000;

/// Server-owned link between a user terminal and its companion agent pane.
pub(crate) struct TerminalAgentLinkState {
    pub(crate) agent_terminal_id: TerminalId,
    pub(crate) mode: TerminalAgentMode,
    pub(crate) setup_sent: bool,
    pub(crate) pending_delivery: VecDeque<String>,
    pub(crate) delivered_proposal_memo: Vec<String>,
    pub(crate) capture: Arc<TerminalAgentCapture>,
    pub(crate) agent_capture: Arc<TerminalAgentCapture>,
}

/// A fenced `run` proposal from an agent awaiting user approval.
pub(crate) struct TerminalAgentProposalState {
    pub(crate) proposal_id: String,
    pub(crate) terminal_id: TerminalId,
    pub(crate) command: String,
}

impl App {
    pub(super) fn handle_terminal_agent_start(
        &mut self,
        id: String,
        params: TerminalAgentStartParams,
    ) -> String {
        let ws_idx = if params.new_workspace {
            let cwd = params.cwd.clone().map(PathBuf::from).unwrap_or_else(|| {
                self.workspace_creation_source().map_or_else(
                    || self.resolve_new_terminal_cwd(None),
                    |index| self.resolved_new_workspace_cwd_from(index),
                )
            });
            match self.create_workspace_with_launch_env(cwd, true, Vec::new()) {
                Ok(index) => {
                    self.emit_workspace_open_events(index);
                    index
                }
                Err(err) => return encode_error(id, "workspace_create_failed", err.to_string()),
            }
        } else if let Some(workspace_id) = params.workspace_id {
            let Some(ws_idx) = self.parse_workspace_id(&workspace_id) else {
                return encode_error(
                    id,
                    "workspace_not_found",
                    format!("workspace {workspace_id} not found"),
                );
            };
            ws_idx
        } else if let Some(active) = self.state.active {
            active
        } else {
            return encode_error(id, "workspace_not_found", "no active workspace");
        };
        let kind_label = self.state.terminal_agent_kind.clone();
        if crate::detect::parse_agent_label(&kind_label).is_none() {
            return encode_error(
                id,
                "terminal_agent_unsupported_kind",
                format!(
                    "configured terminal agent kind {kind_label} is not a supported interactive agent"
                ),
            );
        }
        let mode = self.state.terminal_agent_mode;

        let cwd = params.cwd.map(PathBuf::from).unwrap_or_else(|| {
            self.resolve_new_terminal_cwd(self.focused_pane_cwd_in_workspace(ws_idx))
        });
        let (tab_idx, terminal_pane) =
            match self.create_terminal_agent_tab(ws_idx, cwd.clone(), params.focus) {
                Ok(created) => created,
                Err((code, message)) => return encode_error(id, &code, message),
            };
        let Some(terminal_id) = self.state.terminal_id_for_pane(ws_idx, terminal_pane) else {
            return encode_error(
                id,
                "terminal_agent_start_failed",
                "super terminal tab has no attached terminal",
            );
        };

        let agent_pane = match self.split_terminal_agent_pane(ws_idx, terminal_pane, cwd) {
            Ok(split) => split.1,
            Err((code, message)) => return encode_error(id, &code, message),
        };
        if !self.wait_for_pane_shell(ws_idx, agent_pane) {
            self.discard_terminal_agent_panes(ws_idx, tab_idx, terminal_pane, agent_pane);
            return encode_error(
                id,
                "terminal_agent_pane_busy",
                "the agent pane shell did not become ready",
            );
        }
        let agent_pane_id = self.public_pane_id(ws_idx, agent_pane).unwrap_or_default();
        let name = self.next_terminal_agent_name();
        let started = self.start_agent(crate::api::schema::AgentStartParams {
            name,
            kind: kind_label,
            pane_id: agent_pane_id.clone(),
            args: Vec::new(),
            timeout_ms: None,
        });
        let (agent, _argv) = match started {
            Ok(started) => started,
            Err(err) => {
                self.discard_terminal_agent_panes(ws_idx, tab_idx, terminal_pane, agent_pane);
                return encode_error_body(id, self.terminal_agent_start_error_body(err));
            }
        };
        let Some(agent_terminal_id) = self.state.terminal_id_for_pane(ws_idx, agent_pane) else {
            self.stop_terminal_agent_link(&terminal_id);
            return encode_error(
                id,
                "terminal_agent_start_failed",
                "terminal agent pane has no attached terminal",
            );
        };

        let capture = Arc::new(TerminalAgentCapture::new());
        let agent_capture = Arc::new(TerminalAgentCapture::new());
        agent_capture.clear_setup_pending();
        self.state.terminal_agent_links.insert(
            terminal_id.clone(),
            TerminalAgentLinkState {
                agent_terminal_id: agent_terminal_id.clone(),
                mode,
                setup_sent: false,
                pending_delivery: VecDeque::new(),
                delivered_proposal_memo: Vec::new(),
                capture: capture.clone(),
                agent_capture: agent_capture.clone(),
            },
        );
        if let Some(runtime) = self.terminal_runtimes.get(&terminal_id) {
            runtime.attach_terminal_agent_capture(capture.clone());
        }
        if let Some((agent_ws_idx, agent_pane_id)) =
            self.find_pane_by_terminal_id(&agent_terminal_id)
        {
            if let Some(runtime) = self.lookup_runtime_sender(agent_ws_idx, agent_pane_id) {
                runtime.attach_terminal_agent_capture(agent_capture.clone());
            }
        }
        self.spawn_terminal_agent_flusher(
            terminal_id.clone(),
            terminal_pane,
            capture,
            agent_capture,
        );

        let terminal = self.pane_info(ws_idx, terminal_pane);
        let _ = tab_idx;
        match terminal {
            Some(terminal) => {
                encode_success(id, ResponseResult::TerminalAgentStarted { terminal, agent })
            }
            None => encode_success(id, ResponseResult::AgentInfo { agent }),
        }
    }

    fn terminal_agent_start_error_body(
        &self,
        err: super::agents::AgentStartError,
    ) -> crate::api::schema::ErrorBody {
        use super::agents::AgentStartError as Error;
        match err {
            Error::InvalidName => crate::api::schema::ErrorBody {
                code: "invalid_agent_name".into(),
                message: "terminal agent name could not be generated".into(),
            },
            Error::UnsupportedKind(kind) => crate::api::schema::ErrorBody {
                code: "terminal_agent_unsupported_kind".into(),
                message: format!("unsupported interactive agent kind {kind}"),
            },
            Error::InvalidArgument => crate::api::schema::ErrorBody {
                code: "invalid_agent_argument".into(),
                message: "agent arguments cannot be encoded safely for the target shell".into(),
            },
            Error::InvalidTimeout => crate::api::schema::ErrorBody {
                code: "invalid_agent_timeout".into(),
                message: "agent start timeout is invalid".into(),
            },
            Error::TargetNotFound(target) => crate::api::schema::ErrorBody {
                code: "terminal_agent_pane_not_found".into(),
                message: format!("terminal agent pane {target} not found"),
            },
            Error::TargetBusy(target) => crate::api::schema::ErrorBody {
                code: "terminal_agent_pane_busy".into(),
                message: format!("terminal agent pane {target} is not an available shell"),
            },
            Error::TargetUnavailable(target) => crate::api::schema::ErrorBody {
                code: "terminal_agent_pane_unavailable".into(),
                message: format!("terminal agent pane {target} has no live terminal"),
            },
            Error::InputFailed(message) => crate::api::schema::ErrorBody {
                code: "terminal_agent_start_failed".into(),
                message,
            },
            Error::DuplicateName { name, .. } => crate::api::schema::ErrorBody {
                code: "terminal_agent_name_taken".into(),
                message: format!("terminal agent name {name} is already used"),
            },
        }
    }

    fn wait_for_pane_shell(&self, ws_idx: usize, pane_id: PaneId) -> bool {
        for _ in 0..24 {
            if let Some(runtime) = self.lookup_runtime_sender(ws_idx, pane_id) {
                if let Some(pid) = runtime.child_pid() {
                    if crate::platform::available_pane_shell(pid).is_some() {
                        return true;
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        false
    }

    fn discard_terminal_agent_panes(
        &mut self,
        ws_idx: usize,
        tab_idx: usize,
        terminal_pane: PaneId,
        agent_pane: PaneId,
    ) {
        let terminal_ids: Vec<TerminalId> = [terminal_pane, agent_pane]
            .iter()
            .filter_map(|pane_id| self.state.terminal_id_for_pane(ws_idx, *pane_id))
            .collect();
        if let Some(ws) = self.state.workspaces.get_mut(ws_idx) {
            ws.close_pane(agent_pane);
            ws.close_pane(terminal_pane);
        }
        self.state
            .remove_plugin_pane_records(vec![terminal_pane, agent_pane]);
        self.state.remove_unattached_terminal_ids(terminal_ids);
        self.shutdown_detached_terminal_runtimes();
        self.emit_layout_updated_event(ws_idx, tab_idx);
        self.schedule_session_save();
    }

    fn next_terminal_agent_name(&mut self) -> String {
        let taken: std::collections::HashSet<String> = self
            .collect_agent_infos()
            .into_iter()
            .filter_map(|agent| agent.name)
            .collect();
        let mut index = self.state.next_terminal_agent_name_index.max(1);
        let name = loop {
            let candidate = format!("super-{index}");
            index += 1;
            if !taken.contains(&candidate) || index > MAX_AGENT_NAME_ATTEMPTS {
                break candidate;
            }
        };
        self.state.next_terminal_agent_name_index = index;
        name
    }

    fn create_terminal_agent_tab(
        &mut self,
        ws_idx: usize,
        cwd: PathBuf,
        focus: bool,
    ) -> Result<(usize, PaneId), (String, String)> {
        let (rows, cols) = self.state.new_pane_size(crate::ui::NewPanePlacement::Alone);
        let default_shell = self.state.default_shell.clone();
        let scrollback_limit_bytes = self.state.pane_scrollback_limit_bytes;
        let host_terminal_theme = self.state.host_terminal_theme;
        let host_terminal_appearance = self.pane_host_terminal_appearance();
        let result = self
            .state
            .workspaces
            .get_mut(ws_idx)
            .ok_or_else(|| {
                (
                    "workspace_not_found".to_string(),
                    "workspace disappeared".to_string(),
                )
            })
            .and_then(|ws| {
                ws.create_tab(
                    rows,
                    cols,
                    cwd,
                    scrollback_limit_bytes,
                    host_terminal_theme,
                    host_terminal_appearance,
                    crate::pane::PaneShellConfig::new(&default_shell, self.state.shell_mode),
                    Vec::new(),
                )
                .map_err(|err| ("tab_create_failed".to_string(), err.to_string()))
            });
        let (tab_idx, terminal, runtime) = result?;
        let terminal_id = terminal.id.clone();
        self.terminal_runtimes.insert(terminal_id.clone(), runtime);
        self.state.terminals.insert(terminal_id, terminal);
        let root_pane = self.state.workspaces[ws_idx].tabs[tab_idx].root_pane;
        self.state.remove_alias_shadowed_by_new_pane(root_pane);
        if let Some(tab) = self
            .state
            .workspaces
            .get_mut(ws_idx)
            .and_then(|ws| ws.tabs.get_mut(tab_idx))
        {
            tab.set_custom_name("super".to_string());
        }
        if focus {
            self.state.switch_workspace_tab(ws_idx, tab_idx);
            self.state.mode = crate::app::Mode::Terminal;
        }
        self.schedule_session_save();
        self.emit_tab_created_events(ws_idx, tab_idx);
        Ok((tab_idx, root_pane))
    }

    fn split_terminal_agent_pane(
        &mut self,
        ws_idx: usize,
        pane_id: PaneId,
        cwd: PathBuf,
    ) -> Result<(usize, PaneId), (String, String)> {
        let direction = ratatui::layout::Direction::Horizontal;
        let (rows, cols) = self
            .state
            .new_pane_size(crate::ui::NewPanePlacement::Split {
                ws_idx,
                target: pane_id,
                direction,
                ratio: 0.5,
            });
        let split_cwd = Some(cwd);
        let default_shell = self.state.default_shell.clone();
        let scrollback_limit_bytes = self.state.pane_scrollback_limit_bytes;
        let host_terminal_theme = self.state.host_terminal_theme;
        let host_terminal_appearance = self.pane_host_terminal_appearance();
        let split_result = {
            let Some(ws) = self.state.workspaces.get_mut(ws_idx) else {
                return Err((
                    "pane_split_failed".to_string(),
                    "workspace disappeared".to_string(),
                ));
            };
            ws.split_pane(
                pane_id,
                direction,
                rows,
                cols,
                split_cwd,
                scrollback_limit_bytes,
                host_terminal_theme,
                host_terminal_appearance,
                crate::pane::PaneShellConfig::new(&default_shell, self.state.shell_mode),
                Vec::new(),
                false,
            )
        };
        let (tab_idx, new_pane) = match split_result {
            Some(Ok(result)) => result,
            Some(Err(err)) => {
                return Err(("pane_split_failed".to_string(), err.to_string()));
            }
            None => {
                return Err((
                    "pane_split_failed".to_string(),
                    "terminal pane disappeared".to_string(),
                ));
            }
        };
        self.terminal_runtimes
            .insert(new_pane.terminal.id.clone(), new_pane.runtime);
        self.state
            .remove_alias_shadowed_by_new_pane(new_pane.pane_id);
        self.state
            .terminals
            .insert(new_pane.terminal.id.clone(), new_pane.terminal);
        self.schedule_session_save();
        let pane = self.pane_info(ws_idx, new_pane.pane_id);
        if let Some(pane) = pane {
            self.emit_event(crate::api::schema::EventEnvelope {
                event: crate::api::schema::EventKind::PaneCreated,
                data: crate::api::schema::EventData::PaneCreated { pane },
            });
        }
        self.emit_layout_updated_event(ws_idx, tab_idx);
        Ok((tab_idx, new_pane.pane_id))
    }

    fn spawn_terminal_agent_flusher(
        &mut self,
        terminal_id: TerminalId,
        pane_id: PaneId,
        capture: Arc<TerminalAgentCapture>,
        agent_capture: Arc<TerminalAgentCapture>,
    ) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            tracing::warn!(
                "terminal agent flusher requires a tokio runtime; activity streaming disabled"
            );
            return;
        };
        let events = self.event_tx.clone();
        let task = handle.spawn(async move {
            let mut setup_pending_ticks: u32 = 0;
            loop {
                tokio::time::sleep(FLUSH_INTERVAL).await;
                if capture.shutdown() {
                    break;
                }
                let setup_pending = capture.setup_pending();
                if !capture.has_pending_activity()
                    && !agent_capture.has_pending_activity()
                    && !setup_pending
                {
                    continue;
                }
                if setup_pending {
                    setup_pending_ticks += 1;
                    if setup_pending_ticks > SETUP_GIVE_UP_AFTER_TICKS {
                        tracing::warn!("terminal agent never became ready; giving up setup prompt");
                        capture.clear_setup_pending();
                        continue;
                    }
                }
                let (input, output) = capture.drain();
                let input_text = crate::terminal::agent_link::decode_terminal_input(&input);
                let output_text = crate::terminal::agent_link::decode_terminal_output(&output);
                let (_, agent_output) = agent_capture.drain();
                let agent_text = crate::terminal::agent_link::decode_terminal_output(&agent_output);
                let agent_has_marker =
                    agent_text.contains("HERDR-RUN:") || agent_text.contains("```run");
                if input_text.is_empty()
                    && output_text.is_empty()
                    && !agent_has_marker
                    && !setup_pending
                {
                    continue;
                }
                if events
                    .send(AppEvent::TerminalAgentActivity {
                        pane_id,
                        input_text,
                        output_text,
                    })
                    .await
                    .is_err()
                {
                    break;
                }
                if agent_has_marker
                    && events
                        .send(AppEvent::TerminalAgentProposalsReady { pane_id })
                        .await
                        .is_err()
                {
                    break;
                }
            }
        });
        if let Some(previous) = self
            .terminal_agent_flushers
            .insert(terminal_id, task.abort_handle())
        {
            previous.abort();
        }
    }

    pub(crate) fn handle_terminal_agent_proposals_ready(&mut self, pane_id: PaneId) {
        let Some((ws_idx, _)) = self.find_pane(pane_id) else {
            return;
        };
        let Some(terminal_id) = self.state.terminal_id_for_pane(ws_idx, pane_id) else {
            return;
        };
        if !self.state.terminal_agent_links.contains_key(&terminal_id) {
            return;
        }
        let Some(link) = self.state.terminal_agent_links.get(&terminal_id) else {
            return;
        };
        let Some(agent_terminal_id) = Some(link.agent_terminal_id.clone()) else {
            return;
        };
        let Some((agent_ws_idx, agent_pane_id)) = self.find_pane_by_terminal_id(&agent_terminal_id)
        else {
            return;
        };
        self.detect_terminal_agent_proposals(&terminal_id, agent_ws_idx, agent_pane_id);
    }

    pub(crate) fn handle_terminal_agent_activity(
        &mut self,
        pane_id: PaneId,
        input_text: String,
        output_text: String,
    ) {
        let Some((ws_idx, _)) = self.find_pane(pane_id) else {
            return;
        };
        let Some(terminal_id) = self.state.terminal_id_for_pane(ws_idx, pane_id) else {
            return;
        };
        if !self.state.terminal_agent_links.contains_key(&terminal_id) {
            return;
        }
        if let Some(block) = format_terminal_activity_block(&input_text, &output_text) {
            if let Some(link) = self.state.terminal_agent_links.get_mut(&terminal_id) {
                link.pending_delivery.push_back(block);
                while link.pending_delivery.len() > MAX_PENDING_DELIVERY_BLOCKS {
                    link.pending_delivery.pop_front();
                }
            }
        }
        self.pump_terminal_agent_delivery(&terminal_id);
    }

    fn pump_terminal_agent_delivery(&mut self, terminal_id: &TerminalId) {
        let Some(link) = self.state.terminal_agent_links.get(terminal_id) else {
            return;
        };
        let agent_terminal_id = link.agent_terminal_id.clone();
        let setup_sent = link.setup_sent;
        let mode = link.mode;
        let Some((agent_ws_idx, agent_pane_id)) = self.find_pane_by_terminal_id(&agent_terminal_id)
        else {
            return;
        };
        let Some(agent_terminal) = self.state.terminals.get(&agent_terminal_id) else {
            return;
        };
        if agent_terminal.managed_agent_launch_pending() {
            return;
        }
        if agent_terminal.state == crate::detect::AgentState::Blocked {
            return;
        }
        let agent_ready = agent_terminal.managed_agent_interactive_ready()
            || (agent_terminal.effective_known_agent().is_some()
                && agent_terminal.state == crate::detect::AgentState::Idle);
        if !setup_sent {
            if !agent_ready {
                return;
            }
            let prompt = terminal_agent_setup_prompt(mode);
            if !self.deliver_terminal_agent_prompt(agent_ws_idx, agent_pane_id, &prompt) {
                return;
            }
            if let Some(link) = self.state.terminal_agent_links.get_mut(terminal_id) {
                link.setup_sent = true;
            }
            if let Some(link) = self.state.terminal_agent_links.get(terminal_id) {
                link.capture.clear_setup_pending();
            }
        }
        let mut delivered = 0;
        while delivered < MAX_BLOCKS_PER_PUMP {
            let Some(block) = self
                .state
                .terminal_agent_links
                .get_mut(terminal_id)
                .and_then(|link| link.pending_delivery.pop_front())
            else {
                break;
            };
            if !self.deliver_terminal_agent_prompt(agent_ws_idx, agent_pane_id, &block) {
                if let Some(link) = self.state.terminal_agent_links.get_mut(terminal_id) {
                    link.pending_delivery.push_front(block);
                }
                break;
            }
            delivered += 1;
        }
        self.detect_terminal_agent_proposals(terminal_id, agent_ws_idx, agent_pane_id);
    }

    fn deliver_terminal_agent_prompt(
        &mut self,
        ws_idx: usize,
        pane_id: PaneId,
        text: &str,
    ) -> bool {
        let Some(runtime) = self.lookup_runtime_sender(ws_idx, pane_id) else {
            return false;
        };
        let (text_bytes, enter) = super::api_helpers::encode_api_submission_parts(runtime, text);
        match runtime.queue_user_input_submission(
            Bytes::from(text_bytes),
            Bytes::from(enter),
            TERMINAL_AGENT_PROMPT_SUBMIT_DELAY,
            None,
        ) {
            Ok(_) => true,
            Err(err) => {
                tracing::warn!(err = %err, "terminal agent prompt delivery failed");
                false
            }
        }
    }

    fn detect_terminal_agent_proposals(
        &mut self,
        terminal_id: &TerminalId,
        ws_idx: usize,
        pane_id: PaneId,
    ) {
        let Some(runtime) = self.lookup_runtime_sender(ws_idx, pane_id) else {
            return;
        };
        let snapshot = runtime.recent_unwrapped_text_snapshot(AGENT_READ_SNAPSHOT_LINES);
        let proposals = extract_run_proposals(&snapshot.text);
        if proposals.is_empty() {
            return;
        }
        let mut new_commands = Vec::new();
        {
            let Some(link) = self.state.terminal_agent_links.get_mut(terminal_id) else {
                return;
            };
            for command in proposals {
                if link
                    .delivered_proposal_memo
                    .iter()
                    .any(|seen| seen == &command)
                {
                    continue;
                }
                link.delivered_proposal_memo.push(command.clone());
                while link.delivered_proposal_memo.len() > MAX_DELIVERED_PROPOSAL_MEMO {
                    link.delivered_proposal_memo.remove(0);
                }
                new_commands.push(command);
            }
        }
        if new_commands.is_empty() {
            return;
        }
        for command in new_commands {
            self.state.next_terminal_agent_proposal_id += 1;
            let proposal_id = format!("taprop-{}", self.state.next_terminal_agent_proposal_id);
            self.state
                .terminal_agent_proposals
                .push_back(TerminalAgentProposalState {
                    proposal_id,
                    terminal_id: terminal_id.clone(),
                    command,
                });
            while self.state.terminal_agent_proposals.len() > MAX_PENDING_PROPOSALS {
                self.state.terminal_agent_proposals.pop_front();
            }
        }
        self.render_dirty.request_generic();
        self.render_notify.notify_one();
    }

    pub(super) fn handle_terminal_agent_respond(
        &mut self,
        id: String,
        params: TerminalAgentRespondParams,
    ) -> String {
        let position = self
            .state
            .terminal_agent_proposals
            .iter()
            .position(|proposal| proposal.proposal_id == params.proposal_id);
        let Some(position) = position else {
            return encode_error(
                id,
                "terminal_agent_proposal_not_found",
                format!("proposal {} not found", params.proposal_id),
            );
        };
        let proposal = match self.state.terminal_agent_proposals.remove(position) {
            Some(proposal) => proposal,
            None => {
                return encode_error(
                    id,
                    "terminal_agent_proposal_not_found",
                    format!("proposal {} not found", params.proposal_id),
                );
            }
        };
        if params.approve {
            let Some((ws_idx, pane_id)) = self.find_pane_by_terminal_id(&proposal.terminal_id)
            else {
                return encode_error(
                    id,
                    "terminal_agent_pane_not_found",
                    "the linked terminal pane is gone",
                );
            };
            let Some(runtime) = self.lookup_runtime_sender(ws_idx, pane_id) else {
                return encode_error(
                    id,
                    "terminal_agent_pane_not_found",
                    "the linked terminal pane is gone",
                );
            };
            let bytes = super::api_helpers::encode_api_submission(runtime, &proposal.command);
            if let Err(err) = runtime.try_send_bytes(Bytes::from(bytes)) {
                return encode_error(id, "terminal_agent_send_failed", err.to_string());
            }
        }
        self.render_dirty.request_generic();
        self.render_notify.notify_one();
        encode_success(id, ResponseResult::Ok {})
    }

    /// Resolve the partner pane of a terminal-agent link for symmetric close.
    /// Stops the link first so closing the partner cannot recurse.
    pub(crate) fn terminal_agent_partner_close_target(
        &mut self,
        ws_idx: usize,
        pane_id: PaneId,
    ) -> Option<crate::api::schema::PaneTarget> {
        let terminal_id = self.state.terminal_id_for_pane(ws_idx, pane_id)?;
        let link_key = if self.state.terminal_agent_links.contains_key(&terminal_id) {
            terminal_id.clone()
        } else {
            self.state
                .terminal_agent_links
                .iter()
                .find(|(_, link)| link.agent_terminal_id == terminal_id)
                .map(|(key, _)| key.clone())?
        };
        let partner_terminal_id = if link_key == terminal_id {
            self.state
                .terminal_agent_links
                .get(&link_key)?
                .agent_terminal_id
                .clone()
        } else {
            link_key.clone()
        };
        self.stop_terminal_agent_link(&link_key);
        let (partner_ws_idx, partner_pane_id) =
            self.find_pane_by_terminal_id(&partner_terminal_id)?;
        let pane_id = self.public_pane_id(partner_ws_idx, partner_pane_id)?;
        Some(crate::api::schema::PaneTarget { pane_id })
    }

    pub(crate) fn stop_terminal_agent_link(&mut self, terminal_id: &TerminalId) {
        let Some(link) = self.state.terminal_agent_links.remove(terminal_id) else {
            return;
        };
        link.capture.request_shutdown();
        link.agent_capture.request_shutdown();
        if let Some(runtime) = self.terminal_runtimes.get(terminal_id) {
            runtime.detach_terminal_agent_capture();
        }
        if let Some((agent_ws_idx, agent_pane_id)) =
            self.find_pane_by_terminal_id(&link.agent_terminal_id)
        {
            if let Some(runtime) = self.lookup_runtime_sender(agent_ws_idx, agent_pane_id) {
                runtime.detach_terminal_agent_capture();
            }
        }
        if let Some(handle) = self.terminal_agent_flushers.remove(terminal_id) {
            handle.abort();
        }
        self.state
            .terminal_agent_proposals
            .retain(|proposal| &proposal.terminal_id != terminal_id);
    }

    /// Drop links whose terminal or agent pane is no longer part of the session.
    pub(crate) fn cleanup_terminal_agent_links(&mut self) {
        if self.state.terminal_agent_links.is_empty() {
            return;
        }
        let stale: Vec<TerminalId> = self
            .state
            .terminal_agent_links
            .iter()
            .filter(|(terminal_id, link)| {
                !self.state.terminals.contains_key(*terminal_id)
                    || !self.state.terminals.contains_key(&link.agent_terminal_id)
            })
            .map(|(terminal_id, _)| terminal_id.clone())
            .collect();
        for terminal_id in stale {
            self.stop_terminal_agent_link(&terminal_id);
        }
    }

    pub(crate) fn find_pane_by_terminal_id(
        &self,
        terminal_id: &TerminalId,
    ) -> Option<(usize, PaneId)> {
        for (ws_idx, ws) in self.state.workspaces.iter().enumerate() {
            for tab in &ws.tabs {
                for pane_id in tab.layout.pane_ids() {
                    if let Some(pane) = ws.pane_state(pane_id) {
                        if &pane.attached_terminal_id == terminal_id {
                            return Some((ws_idx, pane_id));
                        }
                    }
                }
            }
        }
        None
    }

    /// Oldest pending terminal-agent proposal, for client projections.
    pub(crate) fn pending_terminal_agent_proposal(
        &self,
    ) -> Option<(&TerminalAgentProposalState, Option<String>, Option<String>)> {
        let proposal = self.state.terminal_agent_proposals.front()?;
        let terminal_pane_id = self
            .find_pane_by_terminal_id(&proposal.terminal_id)
            .and_then(|(ws_idx, pane_id)| self.public_pane_id(ws_idx, pane_id));
        let link = self.state.terminal_agent_links.get(&proposal.terminal_id);
        let agent_pane_id = link
            .and_then(|link| self.find_pane_by_terminal_id(&link.agent_terminal_id))
            .and_then(|(ws_idx, pane_id)| self.public_pane_id(ws_idx, pane_id));
        Some((proposal, terminal_pane_id, agent_pane_id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::Workspace;
    use ratatui::layout::Direction;

    fn app_with_linked_panes() -> (App, PaneId, PaneId, TerminalId) {
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &crate::config::Config::default(),
            crate::app::AppPolicy::TEST,
            None,
            api_rx,
            crate::api::EventHub::default(),
        );
        let mut workspace = Workspace::test_new("terminal-agent-links");
        let terminal_pane = workspace.tabs[0].root_pane;
        let agent_pane = workspace.test_split(Direction::Horizontal);
        app.state.workspaces = vec![workspace];
        app.state.ensure_test_terminals();
        app.state.active = Some(0);
        app.state.selected = 0;
        let terminal_id = app.state.workspaces[0]
            .pane_state(terminal_pane)
            .unwrap()
            .attached_terminal_id
            .clone();
        let agent_terminal_id = app.state.workspaces[0]
            .pane_state(agent_pane)
            .unwrap()
            .attached_terminal_id
            .clone();
        let capture = Arc::new(TerminalAgentCapture::new());
        app.state.terminal_agent_links.insert(
            terminal_id.clone(),
            TerminalAgentLinkState {
                agent_terminal_id: agent_terminal_id.clone(),
                mode: TerminalAgentMode::Conversational,
                setup_sent: false,
                pending_delivery: VecDeque::new(),
                delivered_proposal_memo: Vec::new(),
                capture: capture.clone(),
                agent_capture: Arc::new(TerminalAgentCapture::new()),
            },
        );
        (app, terminal_pane, agent_pane, terminal_id)
    }

    #[test]
    fn terminal_agent_activity_queues_formatted_blocks() {
        let (mut app, terminal_pane, _agent_pane, terminal_id) = app_with_linked_panes();
        app.handle_terminal_agent_activity(
            terminal_pane,
            "ls\n".to_string(),
            "total 0\n".to_string(),
        );
        let link = app.state.terminal_agent_links.get(&terminal_id).unwrap();
        assert_eq!(link.pending_delivery.len(), 1);
        assert_eq!(
            link.pending_delivery.front().unwrap(),
            "[input] ls\n[output] total 0"
        );
    }

    #[test]
    fn terminal_agent_activity_ignores_unlinked_panes() {
        let (mut app, _terminal_pane, agent_pane, terminal_id) = app_with_linked_panes();
        app.handle_terminal_agent_activity(agent_pane, "ls".to_string(), String::new());
        let link = app.state.terminal_agent_links.get(&terminal_id).unwrap();
        assert!(link.pending_delivery.is_empty());
    }

    #[tokio::test]
    async fn closing_either_linked_pane_closes_both() {
        let (mut app, terminal_pane, agent_pane, terminal_id) = app_with_linked_panes();
        let pane_count = app.state.workspaces[0].tabs[0].layout.pane_count();
        assert_eq!(pane_count, 2);

        let terminal_pane_id = app.public_pane_id(0, terminal_pane).unwrap();
        let response = app.handle_api_request(crate::api::schema::Request {
            id: "req_close_terminal".into(),
            method: crate::api::schema::Method::PaneClose(crate::api::schema::PaneTarget {
                pane_id: terminal_pane_id,
            }),
        });
        let response: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(response["result"]["type"], "ok");
        let pane_gone = |app: &App, pane: PaneId| {
            app.state
                .workspaces
                .first()
                .is_none_or(|ws| ws.pane_state(pane).is_none())
        };
        assert!(pane_gone(&app, terminal_pane));
        assert!(pane_gone(&app, agent_pane));
        assert!(!app.state.terminal_agent_links.contains_key(&terminal_id));
    }

    #[tokio::test]
    async fn closing_agent_pane_closes_terminal_pane_too() {
        let (mut app, terminal_pane, agent_pane, terminal_id) = app_with_linked_panes();
        let agent_pane_id = app.public_pane_id(0, agent_pane).unwrap();
        let response = app.handle_api_request(crate::api::schema::Request {
            id: "req_close_agent".into(),
            method: crate::api::schema::Method::PaneClose(crate::api::schema::PaneTarget {
                pane_id: agent_pane_id,
            }),
        });
        let response: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(response["result"]["type"], "ok");
        let pane_gone = |app: &App, pane: PaneId| {
            app.state
                .workspaces
                .first()
                .is_none_or(|ws| ws.pane_state(pane).is_none())
        };
        assert!(pane_gone(&app, agent_pane));
        assert!(pane_gone(&app, terminal_pane));
        assert!(!app.state.terminal_agent_links.contains_key(&terminal_id));
    }

    #[test]
    fn cleanup_drops_links_whose_terminals_vanished() {
        let (mut app, _terminal_pane, _agent_pane, terminal_id) = app_with_linked_panes();
        let agent_terminal_id = app.state.terminal_agent_links[&terminal_id]
            .agent_terminal_id
            .clone();
        app.state.terminals.remove(&agent_terminal_id);
        app.cleanup_terminal_agent_links();
        assert!(!app.state.terminal_agent_links.contains_key(&terminal_id));
    }

    #[test]
    fn stopping_link_clears_pending_proposals() {
        let (mut app, _terminal_pane, _agent_pane, terminal_id) = app_with_linked_panes();
        app.state
            .terminal_agent_proposals
            .push_back(TerminalAgentProposalState {
                proposal_id: "taprop-1".to_string(),
                terminal_id: terminal_id.clone(),
                command: "cargo test".to_string(),
            });
        app.stop_terminal_agent_link(&terminal_id);
        assert!(app.state.terminal_agent_proposals.is_empty());
    }

    #[test]
    fn respond_rejects_unknown_proposals() {
        let (mut app, _terminal_pane, _agent_pane, _terminal_id) = app_with_linked_panes();
        let response = app.handle_terminal_agent_respond(
            "req_respond".to_string(),
            TerminalAgentRespondParams {
                proposal_id: "taprop-missing".to_string(),
                approve: true,
            },
        );
        let response: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(
            response["error"]["code"],
            "terminal_agent_proposal_not_found"
        );
    }

    #[test]
    fn respond_approve_requires_a_live_terminal_pane() {
        let (mut app, terminal_pane, _agent_pane, terminal_id) = app_with_linked_panes();
        app.state
            .terminal_agent_proposals
            .push_back(TerminalAgentProposalState {
                proposal_id: "taprop-2".to_string(),
                terminal_id: terminal_id.clone(),
                command: "echo hi".to_string(),
            });
        app.state.workspaces[0].remove_pane(terminal_pane);
        let response = app.handle_terminal_agent_respond(
            "req_respond_gone".to_string(),
            TerminalAgentRespondParams {
                proposal_id: "taprop-2".to_string(),
                approve: true,
            },
        );
        let response: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(response["error"]["code"], "terminal_agent_pane_not_found");
        assert!(app.state.terminal_agent_proposals.is_empty());
    }

    #[tokio::test]
    async fn start_with_new_workspace_creates_a_workspace_holding_the_pair() {
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &crate::config::Config::default(),
            crate::app::AppPolicy::TEST,
            None,
            api_rx,
            crate::api::EventHub::default(),
        );
        app.state.default_shell = if cfg!(windows) {
            "cmd.exe".to_string()
        } else {
            "/bin/sh".to_string()
        };
        app.state.terminal_agent_kind = "pi".to_string();
        let workspaces_before = app.state.workspaces.len();

        let response = app.handle_api_request(crate::api::schema::Request {
            id: "req_terminal_agent_new_ws".into(),
            method: crate::api::schema::Method::TerminalAgentStart(
                crate::api::schema::TerminalAgentStartParams {
                    workspace_id: None,
                    cwd: None,
                    focus: true,
                    new_workspace: true,
                },
            ),
        });
        let response: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(response["result"]["type"], "terminal_agent_started");
        assert_eq!(app.state.workspaces.len(), workspaces_before + 1);
        let ws_idx = app.state.workspaces.len() - 1;
        let tab_idx = app.state.workspaces[ws_idx].active_tab;
        let panes: Vec<_> = app.state.workspaces[ws_idx].tabs[tab_idx].layout.pane_ids();
        assert_eq!(panes.len(), 2);
        let terminal_id = app.state.workspaces[ws_idx].tabs[tab_idx].panes[&panes[0]]
            .attached_terminal_id
            .clone();
        assert!(app.state.terminal_agent_links.contains_key(&terminal_id));

        let runtimes: Vec<_> = app.terminal_runtimes.drain().collect();
        for (_terminal_id, runtime) in runtimes {
            runtime.shutdown();
        }
    }

    #[tokio::test]
    async fn start_rejects_unsupported_agent_kind() {
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &crate::config::Config::default(),
            crate::app::AppPolicy::TEST,
            None,
            api_rx,
            crate::api::EventHub::default(),
        );
        let mut workspace = Workspace::test_new("terminal-agent-kind");
        workspace.test_add_tab(Some("shell"));
        app.state.workspaces = vec![workspace];
        app.state.ensure_test_terminals();
        app.state.active = Some(0);
        app.state.terminal_agent_kind = "not-an-agent".to_string();

        let response = app.handle_api_request(crate::api::schema::Request {
            id: "req_terminal_agent_start".into(),
            method: crate::api::schema::Method::TerminalAgentStart(
                crate::api::schema::TerminalAgentStartParams::default(),
            ),
        });
        let response: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(response["error"]["code"], "terminal_agent_unsupported_kind");
    }
}
