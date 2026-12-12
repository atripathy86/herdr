use serde::{Deserialize, Serialize};

use crate::cli::projection::{cli_params, Field, Input};
use crate::cli::workspace_bindings as bindings;

fn default_focus() -> bool {
    true
}

fn is_focus_default(value: &bool) -> bool {
    *value
}

fn proposal_id() -> Input<String> {
    Input::positional("proposal_id", 0, |slot, value| {
        *slot = value.to_owned();
        Ok(())
    })
    .value_name("PROPOSAL_ID")
}

fn approve() -> Input<bool> {
    Input::flag("approve", |slot, _| {
        *slot = true;
        Ok(())
    })
}

fn dismiss() -> Input<bool> {
    Input::flag("dismiss", |slot, _| {
        *slot = false;
        Ok(())
    })
}

cli_params! {
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct TerminalAgentStartParams => TerminalAgentStartProjection {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub workspace_id: Option<String> => Field::new(None).input(
            super::tabs::workspace_option("WORKSPACE_ID").order(0)
        ),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub cwd: Option<String> => Field::new(None).input(bindings::optional_text("cwd", "PATH").path().order(1)),
        #[serde(default = "default_focus", skip_serializing_if = "is_focus_default")]
        pub focus: bool => Field::new(default_focus())
            .input(bindings::boolean("focus", true).order(2))
            .input(bindings::boolean("no-focus", false).order(3)),
        #[serde(default, skip_serializing_if = "super::is_false")]
        pub new_workspace: bool => Field::new(false).input(
            bindings::boolean("new-workspace", true).order(4)
        ),
    }
}

impl Default for TerminalAgentStartParams {
    fn default() -> Self {
        Self {
            workspace_id: None,
            cwd: None,
            focus: true,
            new_workspace: false,
        }
    }
}

cli_params! {
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct TerminalAgentRespondParams => TerminalAgentRespondProjection {
        pub proposal_id: String => Field::new(String::new()).input(proposal_id()),
        pub approve: bool => Field::new(true)
            .input(approve().order(1))
            .input(dismiss().order(2)),
    }
}
