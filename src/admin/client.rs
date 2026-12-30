//! The command line of the admin API: `anttp apps ...` and `anttp contacts ...`, for an AntTP that is running.

use clap::Subcommand;
use reqwest::{Client, Method, StatusCode};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use crate::admin;
use crate::admin::contact::{is_deceptive, Contact, ContactList, ContactState, ContactUpdate, NewContact, Refreshed};
use crate::config::anttp_config::AntTpConfig;
use crate::admin::permission::{AppSettings, AppState};

#[derive(Subcommand, Clone, Debug)]
pub enum Command {
    /// Choose which apps may write, in an AntTP that is running with --app-permissions
    #[command(subcommand)]
    Apps(AppsCommand),
    /// Keep a private list of the identities you know, or have blocked, in an AntTP that is running
    #[command(subcommand)]
    Contacts(ContactsCommand),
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

#[derive(Subcommand, Clone, Debug)]
pub enum ContactsCommand {
    /// List your contacts
    List,
    /// Show everything about a contact
    Get { identity: String },
    /// Add an identity that you know, once you have checked whose it is
    Add {
        /// Address of any document of the identity
        address: String,
        /// Your own name for it
        nickname: String,
        /// E.g. how you checked the identity
        #[arg(long)]
        notes: Option<String>,
    },
    /// Change a contact. What isn't given stays as it is
    Update {
        identity: String,
        #[arg(long)]
        nickname: Option<String>,
        #[arg(long)]
        state: Option<ContactState>,
        /// Empty to remove them
        #[arg(long)]
        notes: Option<String>,
    },
    /// Block an identity, whether or not it is a contact yet
    Block { identity: String },
    /// Remove a contact, so that its identity is unknown again
    Remove { identity: String },
    /// Look up the latest keys and claims of a contact, or of every contact
    Refresh { identity: Option<String> },
}

const NO_QUERY: &[(&str, &str)] = &[];

/// Runs a command, and returns what to print.
pub async fn run(config: &AntTpConfig, command: &Command) -> Result<String, String> {
    let result = match command {
        Command::Apps(command) => run_apps(config, command).await,
        Command::Contacts(command) => run_contacts(config, command).await,
    };
    // an error can quote what someone else wrote, e.g. an invalid identity document
    result.map_err(|e| printable(&e))
}

/// Why a request failed.
struct Failure {
    /// Not set if there was no response.
    status: Option<StatusCode>,
    message: String,
    /// The contact that is in the way, if there is one already.
    identity: Option<String>,
}

fn read<T: DeserializeOwned>(body: Value) -> Result<T, String> {
    serde_json::from_value(body).map_err(|e| format!("unexpected response: {}", e))
}

async fn run_apps(config: &AntTpConfig, command: &AppsCommand) -> Result<String, String> {
    let send = async |method, query: &[(&str, &str)], body| send(config, method, "/apps", query, body).await.map_err(|e| e.message);
    let settings = match command {
        AppsCommand::List => {
            let apps: Vec<AppSettings> = read(send(Method::GET, NO_QUERY, None).await?["apps"].take())?;
            return Ok(if apps.is_empty() { "No apps are allowed or blocked".to_string() } else { apps.iter().map(describe).collect::<Vec<_>>().join("\n") });
        }
        AppsCommand::Allow { origin, expires_in } => {
            let mut update = json!({ "origin": origin, "write": AppState::Allowed });
            if let Some(expires_in) = expires_in {
                update["expires_in"] = json!(expires_in);
            }
            send(Method::PUT, NO_QUERY, Some(update)).await?
        }
        AppsCommand::Block { origin } => send(Method::PUT, NO_QUERY, Some(json!({ "origin": origin, "write": AppState::Blocked }))).await?,
        AppsCommand::Remove { origin } => send(Method::DELETE, &[("origin", origin)], None).await?,
    };
    read(settings).map(|settings| describe(&settings))
}

async fn run_contacts(config: &AntTpConfig, command: &ContactsCommand) -> Result<String, String> {
    const PATH: &str = "/contacts";
    const REFRESH_PATH: &str = "/contacts/refresh";
    let send_any = async |method, path, query: &[(&str, &str)], body| send(config, method, path, query, body).await;
    let send = async |method, path, query: &[(&str, &str)], body| send_any(method, path, query, body).await.map_err(|e| e.message);
    let contact = match command {
        ContactsCommand::List => {
            let list: ContactList = read(send(Method::GET, PATH, NO_QUERY, None).await?)?;
            return Ok(describe_contacts(&list));
        }
        ContactsCommand::Get { identity } => {
            return read(send(Method::GET, PATH, &[("identity", identity)], None).await?).map(|contact| describe_fully(&contact));
        }
        ContactsCommand::Refresh { identity: None } => {
            let refreshed: Refreshed = read(send(Method::POST, REFRESH_PATH, NO_QUERY, None).await?)?;
            let failed = refreshed.failed.iter().map(|failed| format!("\ncannot refresh {}: {}", failed.identity, printable(&failed.error)));
            return Ok(describe_contacts(&refreshed.list) + &failed.collect::<String>());
        }
        ContactsCommand::Refresh { identity: Some(identity) } => {
            return read(send(Method::POST, REFRESH_PATH, &[("identity", identity)], None).await?).map(|contact| describe_fully(&contact));
        }
        ContactsCommand::Add { address, nickname, notes } => {
            let new = NewContact { address: address.clone(), nickname: Some(nickname.clone()), state: ContactState::Known, notes: notes.clone() };
            send(Method::POST, PATH, NO_QUERY, Some(json!(new))).await?
        }
        ContactsCommand::Update { identity, nickname, state, notes } => {
            let update = ContactUpdate { identity: identity.clone(), nickname: nickname.clone(), state: *state, notes: notes.clone() };
            send(Method::PUT, PATH, NO_QUERY, Some(json!(update))).await?
        }
        ContactsCommand::Block { identity } => {
            let update = |identity: &str| json!(ContactUpdate { identity: identity.to_string(), state: Some(ContactState::Blocked), ..Default::default() });
            match send_any(Method::PUT, PATH, NO_QUERY, Some(update(identity))).await {
                Err(Failure { status: Some(StatusCode::NOT_FOUND), .. }) => {
                    let new = NewContact { address: identity.clone(), nickname: None, state: ContactState::Blocked, notes: None };
                    match send_any(Method::POST, PATH, NO_QUERY, Some(json!(new))).await {
                        // it is the address of a later document of a contact
                        Err(Failure { identity: Some(identity), .. }) => send(Method::PUT, PATH, NO_QUERY, Some(update(&identity))).await?,
                        result => result.map_err(|e| e.message)?,
                    }
                }
                result => result.map_err(|e| e.message)?,
            }
        }
        ContactsCommand::Remove { identity } => {
            let removed: Contact = read(send(Method::DELETE, PATH, &[("identity", identity)], None).await?)?;
            return Ok(format!("{} removed", removed.identity));
        }
    };
    read(contact).map(|contact| describe_contact(&contact))
}

/// Text that is safe to show in a terminal, whoever wrote it.
fn printable(text: &str) -> String {
    text.chars().map(|c| if is_deceptive(c) { '\u{fffd}' } else { c }).collect()
}

fn describe_contacts(list: &ContactList) -> String {
    if list.contacts.is_empty() { "You have no contacts".to_string() } else { list.contacts.iter().map(describe_contact).collect::<Vec<_>>().join("\n") }
}

fn describe_contact(contact: &Contact) -> String {
    let state = match contact.state {
        ContactState::Known => "known",
        ContactState::Blocked => "blocked",
    };
    let nickname = contact.nickname.as_ref().map(|nickname| format!(" as {}", printable(nickname))).unwrap_or_default();
    format!("{} {}{}", contact.identity, state, nickname)
}

fn describe_fully(contact: &Contact) -> String {
    let details = &contact.details;
    let mut lines = vec![describe_contact(contact)];
    lines.extend(contact.notes.iter().map(|notes| format!("notes: {}", printable(notes))));
    lines.push(format!("latest document: {}, whose key was {} at {}", details.head, details.key_status, details.resolved.to_rfc3339()));
    // said to be a claim on every line, as an impostor can claim anything
    lines.extend(details.claims.iter().map(|(key, value)| format!("claims {}: {}", printable(key), printable(value))));
    lines.join("\n")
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

/// Sends a request to the admin API.
async fn send(config: &AntTpConfig, method: Method, path: &str, query: &[(&str, &str)], body: Option<Value>) -> Result<Value, Failure> {
    let address = admin::address(config.admin_port);
    let failed = |message: String| Failure { status: None, message, identity: None };
    let not_running = |e: String| failed(format!("{}. Is AntTP running?", e));
    let token = std::fs::read_to_string(&config.admin_token_file)
        .map_err(|e| not_running(format!("cannot read the admin token in [{}]: {}", config.admin_token_file, e)))?;
    // AntTP may be the proxy of this computer, which the token must not be sent to
    let client = Client::builder().no_proxy().build().map_err(|e| failed(e.to_string()))?;
    let mut request = client.request(method, format!("http://{}{}", address, path)).query(query).bearer_auth(token.trim());
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request.send().await.map_err(|e| not_running(format!("cannot connect to the admin port [{}]: {}", address, e)))?;
    let status = response.status();
    let text = response.text().await.map_err(|e| failed(e.to_string()))?;
    let body: Value = serde_json::from_str(&text).unwrap_or_default();
    if status.is_success() {
        Ok(body)
    } else {
        Err(Failure {
            status: Some(status),
            message: body["error"].as_str().map_or_else(|| format!("{}: {}", status, text), str::to_string),
            identity: body["identity"].as_str().map(str::to_string),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_text_from_others_cannot_control_the_terminal() {
        assert_eq!(printable("alice \u{e9}\u{4e2d}"), "alice \u{e9}\u{4e2d}");
        assert_eq!(printable("a\u{1b}[2J\nb\u{202e}"), "a\u{fffd}[2J\u{fffd}b\u{fffd}");
    }
}
