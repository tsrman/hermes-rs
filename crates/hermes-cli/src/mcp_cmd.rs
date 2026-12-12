//! `hsr mcp` CLI subcommands and interactive `/mcp` + `/reload` slash helpers.

use std::path::Path;

use clap::Subcommand;
use hermes_runtime::config::{list_configured_mcp_servers, load_chat_settings, set_config_value};
use hermes_runtime::mcp::McpServerConfig;

use crate::ui::ReplState;

#[derive(Subcommand)]
pub enum Command {
    /// List configured MCP servers (including disabled entries).
    List {
        /// Emit machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Enable an MCP server in `config.yaml` (`mcp_servers.<name>.enabled = true`).
    Enable {
        /// Server name under `mcp_servers:` in `config.yaml`.
        name: String,
    },
    /// Disable an MCP server in `config.yaml` (`mcp_servers.<name>.enabled = false`).
    Disable {
        /// Server name under `mcp_servers:` in `config.yaml`.
        name: String,
    },
}

pub fn run(home: Option<&Path>, command: Option<Command>) -> Result<u8, String> {
    let cmd = command.unwrap_or(Command::List { json: false });
    match cmd {
        Command::List { json } => {
            let servers = list_configured_mcp_servers(home)?;
            if json {
                let out = serde_json::json!({ "mcp_servers": servers });
                println!(
                    "{}",
                    serde_json::to_string_pretty(&out).unwrap_or_else(|_| out.to_string())
                );
            } else if servers.is_empty() {
                println!("No MCP servers configured in config.yaml.");
            } else {
                println!("Configured MCP servers ({}):", servers.len());
                for s in &servers {
                    let state = if s.enabled { "enabled" } else { "disabled" };
                    let defer = if s.defer { " defer" } else { "" };
                    println!(
                        "  {:<20} {:<8} {:<6} [trust={}{}] {}",
                        s.name, state, s.transport, s.trust, defer, s.target
                    );
                }
            }
            Ok(0)
        }
        Command::Enable { name } => toggle_server(home, &name, true),
        Command::Disable { name } => toggle_server(home, &name, false),
    }
}

fn toggle_server(home: Option<&Path>, name: &str, enabled: bool) -> Result<u8, String> {
    let home = home.ok_or("profile root is unavailable")?;
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.contains('.') {
        return Err(format!("invalid MCP server name '{name}'"));
    }
    let servers = list_configured_mcp_servers(Some(home))?;
    if !servers.iter().any(|s| s.name == trimmed) {
        return Err(format!(
            "MCP server '{trimmed}' is not defined under mcp_servers in config.yaml"
        ));
    }
    let key = format!("mcp_servers.{trimmed}.enabled");
    set_config_value(home, &key, if enabled { "true" } else { "false" })?;
    println!(
        "MCP server '{trimmed}' {}.",
        if enabled { "enabled" } else { "disabled" }
    );
    Ok(0)
}

/// Render `/mcp` status for interactive REPL and TUI sessions.
pub fn format_mcp_status(home: Option<&Path>, active: &[McpServerConfig]) -> String {
    match list_configured_mcp_servers(home) {
        Ok(servers) if !servers.is_empty() => {
            let mut lines = vec![format!(
                "MCP servers ({} configured, {} active in session):",
                servers.len(),
                active.len()
            )];
            for s in servers {
                let state = if s.enabled { "enabled" } else { "disabled" };
                let defer = if s.defer { ", defer" } else { "" };
                lines.push(format!(
                    "  {:<18} {:<8} {:<6} ({}{})  {}",
                    s.name, state, s.transport, s.trust, defer, s.target
                ));
            }
            lines.push(
                "Tip: run `/reload mcp` (or `/mcp reload`) to reconnect after editing config.yaml."
                    .into(),
            );
            lines.join("\n")
        }
        _ if !active.is_empty() => {
            let mut lines = vec![format!("Active MCP servers ({}):", active.len())];
            for s in active {
                lines.push(format!("  {}", s.name));
            }
            lines.join("\n")
        }
        _ => "No MCP servers configured. Add entries under `mcp_servers:` in config.yaml, then run `/reload mcp`.".into(),
    }
}

/// Shut down pooled MCP connections and reload `mcp_servers` from `config.yaml`.
pub async fn reload_mcp(home: Option<&Path>, state: &mut ReplState) -> (bool, String) {
    state.mcp_pool.shutdown().await;
    match load_chat_settings(home) {
        Ok(settings) => {
            let count = settings.mcp_servers.len();
            state.request.set_mcp_servers(settings.mcp_servers);
            (
                false,
                format!(
                    "Reloaded MCP configuration ({count} enabled server(s)); connections will re-establish on the next turn."
                ),
            )
        }
        Err(err) => (true, format!("Failed to reload MCP configuration: {err}")),
    }
}

/// Refresh installed skills from `<profile>/skills/` and report count.
pub fn reload_skills(home: Option<&Path>) -> String {
    let skills = hermes_runtime::context_refs::list_skill_commands(home);
    format!(
        "Reloaded skills catalog: {} skill(s) available (run `/skills` to list).",
        skills.len()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_and_toggle_mcp_servers_updates_config_yaml() {
        let dir = std::env::temp_dir().join(format!("hermes-mcp-cmd-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(
            dir.join("config.yaml"),
            "mcp_servers:\n  docs:\n    url: https://example.test/mcp\n    trust: untrusted\n  local:\n    command: npx\n    args: ['-y', 'demo']\n    enabled: false\n",
        )
        .expect("write");

        let list = list_configured_mcp_servers(Some(&dir)).expect("list");
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].name, "docs");
        assert!(list[0].enabled);
        assert_eq!(list[0].transport, "http");
        assert_eq!(list[0].trust, "untrusted");
        assert_eq!(list[1].name, "local");
        assert!(!list[1].enabled);
        assert_eq!(list[1].transport, "stdio");

        assert_eq!(toggle_server(Some(&dir), "local", true).expect("enable"), 0);
        assert_eq!(
            toggle_server(Some(&dir), "docs", false).expect("disable"),
            0
        );

        let updated = list_configured_mcp_servers(Some(&dir)).expect("list2");
        assert!(!updated[0].enabled);
        assert!(updated[1].enabled);

        assert!(toggle_server(Some(&dir), "missing", true).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
