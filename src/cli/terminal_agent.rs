use clap::Command;

use crate::api::schema::terminal_agent::{
    TerminalAgentRespondProjection, TerminalAgentStartProjection,
};
use crate::api::schema::Method;

use super::projection::{self, Leaf};

const LEAVES: [Leaf; 2] = [
    Leaf {
        name: "start",
        about: "Create a super terminal: a tab pairing a terminal with a linked terminal agent",
        id: "cli:terminal-agent:start",
        arguments: TerminalAgentStartProjection::arguments,
        method: |matches| {
            TerminalAgentStartProjection::from_matches(matches).map(Method::TerminalAgentStart)
        },
    },
    Leaf {
        name: "respond",
        about: "Approve or dismiss a terminal agent command proposal",
        id: "cli:terminal-agent:respond",
        arguments: TerminalAgentRespondProjection::arguments,
        method: |matches| {
            TerminalAgentRespondProjection::from_matches(matches).map(Method::TerminalAgentRespond)
        },
    },
];

pub(crate) fn command() -> Command {
    Command::new("terminal-agent")
        .about("Manage terminal-agent super terminals over the socket API")
        .subcommand_required(true)
        .subcommands(LEAVES.iter().map(Leaf::command))
}

pub(super) fn run_terminal_agent_command(args: &[String]) -> std::io::Result<i32> {
    super::run_json_request(request(args))
}

fn request(args: &[String]) -> Result<crate::api::schema::Request, projection::ParseError> {
    projection::group_request(command(), &LEAVES, args)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> crate::api::schema::Request {
        request(&args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>()).unwrap()
    }

    #[test]
    fn terminal_agent_start_defaults_to_focused_workspace_and_focus() {
        let request = parse(&["start"]);
        assert_eq!(
            serde_json::to_value(&request).unwrap()["method"],
            "terminal_agent.start"
        );
        assert_eq!(
            serde_json::to_value(&request).unwrap()["params"],
            serde_json::json!({})
        );
    }

    #[test]
    fn terminal_agent_start_accepts_workspace_and_no_focus() {
        let request = parse(&["start", "--workspace", "workspace_1", "--no-focus"]);
        let value = serde_json::to_value(&request).unwrap();
        assert_eq!(value["params"]["workspace_id"], "workspace_1");
        assert_eq!(value["params"]["focus"], false);
    }

    #[test]
    fn terminal_agent_start_supports_new_workspace() {
        let request = parse(&["start", "--new-workspace"]);
        assert_eq!(
            serde_json::to_value(&request).unwrap()["params"],
            serde_json::json!({"new_workspace": true})
        );
    }

    #[test]
    fn terminal_agent_respond_defaults_to_approve_and_supports_dismiss() {
        let request = parse(&["respond", "taprop-1"]);
        assert_eq!(
            serde_json::to_value(&request).unwrap()["params"],
            serde_json::json!({"proposal_id": "taprop-1", "approve": true})
        );
        let request = parse(&["respond", "taprop-1", "--dismiss"]);
        assert_eq!(
            serde_json::to_value(&request).unwrap()["params"],
            serde_json::json!({"proposal_id": "taprop-1", "approve": false})
        );
    }

    #[test]
    fn terminal_agent_command_validates() {
        command().debug_assert();
    }
}
