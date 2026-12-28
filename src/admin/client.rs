//! The command line of the admin API: `anttp apps ...`, for an AntTP that is running.

use clap::Subcommand;
use reqwest::{Client, Method};
use serde_json::json;
use crate::admin;
use crate::config::anttp_config::AntTpConfig;
use crate::permission::{AppSettings, AppState};

#[derive(Subcommand, Clone, Debug)]
pub enum Command {
    /// Choose which apps may write, in an AntTP that is running with --app-permissions
    #[command(subcommand)]
    Apps(AppsCommand),
}

#[derive(Subcommand, Clone, Debug)]
pub enum AppsCommand {
    /// List the apps that are allowed or blocked
    List,
    /// Allow an app to write, spend from your wallet and use your app key
    Allow {
        /// The origin of the app, e.g. anttp://my-app, or "none" for programs that send none, e.g. curl
        origin: String,
        /// Seconds until the app has to be allowed again. It also does once AntTP restarts
        #[arg(long)]
        expires_in: Option<u64>,
    },
    /// Block an app, so that you aren't asked about it again
    Block { origin: String },
    /// Forget an app, so that you are asked about it again
    Remove { origin: String },
}

/// Runs a command, and returns what to print.
pub async fn run(config: &AntTpConfig, command: &Command) -> Result<String, String> {
    let Command::Apps(command) = command;
    let none: &[(&str, &str)] = &[];
    let settings = match command {
        AppsCommand::List => {
            let mut response = send(config, Method::GET, none, None).await?;
            let apps: Vec<AppSettings> = serde_json::from_value(response["apps"].take()).map_err(|e| format!("unexpected response: {}", e))?;
            return Ok(if apps.is_empty() { "No apps are allowed or blocked".to_string() } else { apps.iter().map(describe).collect::<Vec<_>>().join("\n") });
        }
        AppsCommand::Allow { origin, expires_in } => {
            let mut update = json!({ "origin": origin, "write": AppState::Allowed });
            if let Some(expires_in) = expires_in {
                update["expires_in"] = json!(expires_in);
            }
            send(config, Method::PUT, none, Some(update)).await?
        }
        AppsCommand::Block { origin } => send(config, Method::PUT, none, Some(json!({ "origin": origin, "write": AppState::Blocked }))).await?,
        AppsCommand::Remove { origin } => send(config, Method::DELETE, &[("origin", origin)], None).await?,
    };
    serde_json::from_value(settings).map(|settings| describe(&settings)).map_err(|e| format!("unexpected response: {}", e))
}

fn describe(app: &AppSettings) -> String {
    let state = match app.write {
        AppState::Allowed => "allowed",
        AppState::Undecided => "undecided",
        AppState::Blocked => "blocked",
    };
    let mut line = format!("{} {}", app.origin, state);
    if let Some(expires_in) = app.expires_in {
        line += &format!(", for {} seconds", expires_in);
    }
    if let Some(content) = &app.content {
        line += &format!(", while it leads to {}", content);
    }
    line
}

async fn send(config: &AntTpConfig, method: Method, query: &[(&str, &str)], body: Option<serde_json::Value>) -> Result<serde_json::Value, String> {
    let address = admin::address(config.admin_port);
    let not_running = |e: String| format!("{}. Is AntTP running with --app-permissions?", e);
    let token = std::fs::read_to_string(&config.admin_token_file)
        .map_err(|e| not_running(format!("cannot read the admin token in [{}]: {}", config.admin_token_file, e)))?;
    // AntTP may be the proxy of this computer, which the token must not be sent to
    let client = Client::builder().no_proxy().build().map_err(|e| e.to_string())?;
    let mut request = client.request(method, format!("http://{}/apps", address)).query(query).bearer_auth(token.trim());
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request.send().await.map_err(|e| not_running(format!("cannot connect to the admin port [{}]: {}", address, e)))?;
    let status = response.status();
    let text = response.text().await.map_err(|e| e.to_string())?;
    let body: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
    if status.is_success() {
        Ok(body)
    } else {
        Err(body["error"].as_str().map_or_else(|| format!("{}: {}", status, text), str::to_string))
    }
}
