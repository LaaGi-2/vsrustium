//! The main-thread side of `vscode.authentication`: workbench/api/browser/mainThreadAuthentication.ts. Providers
//! (the built-in `github` one, for Copilot) register from the extension host; `getSession` asks the provider's
//! `ExtHostAuthentication` proxy for its sessions and creates one when the caller asks for it.
//!
//! Left out: the "allow this extension to use the account" prompts and the Accounts menu badge, so an extension that
//! asks for a session gets it. Dynamic (MCP) authentication providers.

use std::collections::BTreeMap;

use gpui::{AsyncApp, Bounds, Context, Pixels, WeakEntity, Window};
use serde_json::{Value, json};

use crate::commands::{Outcome, error_value};
use crate::menus::MenuAction;
use crate::notifications::{Notification, Severity};
use crate::quick_input::{Entry, Event, Item, Kind, QuickInput};
use crate::workbench::Workbench;

const PROXY: &str = "ExtHostAuthentication";
const GITHUB_DEFAULT_SCOPES: [&str; 1] = ["user:email"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthAccount {
    pub provider_id: String,
    pub provider_label: String,
    pub account_id: String,
    pub account_label: String,
    pub session_ids: Vec<String>,
}

struct Provider {
    label: String,
}

#[derive(Default)]
pub struct AuthenticationProviders {
    providers: BTreeMap<String, Provider>,
    pub accounts: Vec<AuthAccount>,
}

impl Workbench {
    pub fn handle_authentication_request(&mut self, method: &str, args: &[Value], cx: &mut Context<Self>) -> Outcome {
        let text = |index: usize| args.get(index).and_then(Value::as_str).unwrap_or_default().to_owned();
        match method {
            "$registerAuthenticationProvider" => {
                let (id, label) = parse_register_provider_args(args);
                self.authentication.providers.insert(id.clone(), Provider { label });
                let weak = cx.entity().downgrade();
                cx.spawn(async move |_, cx| refresh_provider_accounts(weak, id, cx).await).detach();
                Outcome::done()
            }
            "$unregisterAuthenticationProvider" => {
                let id = text(0);
                self.authentication.providers.remove(&id);
                self.authentication.accounts.retain(|account| account.provider_id != id);
                cx.notify();
                Outcome::done()
            }
            // The provider registers when the host activates the extension that contributes it.
            "$ensureProvider" => {
                let id = text(0);
                if self.authentication.providers.contains_key(&id) {
                    return Outcome::done();
                }
                let activation = self.host.activate_by_event(&format!("onAuthenticationRequest:{id}"));
                let (sender, receiver) = futures::channel::oneshot::channel();
                cx.background_executor()
                    .spawn(async move {
                        let _ = activation.await;
                        let _ = sender.send(Ok(Value::Null));
                    })
                    .detach();
                Outcome::Pending(receiver)
            }
            // The provider changed its sessions: the host tells the extensions listening to `onDidChangeSessions`.
            "$sendDidChangeSessions" => {
                let id = text(0);
                let label = self.authentication.providers.get(&id).map(|provider| provider.label.clone()).unwrap_or_else(|| id.clone());
                self.host.send(PROXY, "$onDidChangeAuthenticationSessions", vec![json!(id), json!(label)]);
                let weak = cx.entity().downgrade();
                cx.spawn(async move |_, cx| refresh_provider_accounts(weak, id, cx).await).detach();
                Outcome::done()
            }
            "$getAccounts" => self.run_authentication(Job::Accounts(text(0)), cx),
            "$removeSession" => self.run_authentication(Job::Remove(text(0), text(1)), cx),
            "$getSession" => self.run_authentication(Job::Session(SessionRequest::new(args)), cx),
            // `$waitForUriHandler`, `$showContinueNotification` and the other dynamic provider calls.
            _ => Outcome::done(),
        }
    }

    /// Runs `job` on the main thread and answers the host with its result.
    fn run_authentication(&mut self, job: Job, cx: &mut Context<Self>) -> Outcome {
        let (sender, receiver) = futures::channel::oneshot::channel();
        cx.spawn(async move |this, cx| {
            let _ = sender.send(perform(&this, cx, job).await);
        })
        .detach();
        Outcome::Pending(receiver)
    }

    pub(crate) fn register_authentication_commands(&mut self) {
        self.commands.register("workbench.action.signInWithGitHub", |workbench, _, _, cx| {
            let scopes = GITHUB_DEFAULT_SCOPES.iter().map(|s| (*s).to_owned()).collect();
            workbench.sign_in_with_provider("github", scopes, cx)
        });
        self.commands.register("workbench.action.signInWithGitHubEnterprise", |workbench, _, _, cx| {
            let scopes = GITHUB_DEFAULT_SCOPES.iter().map(|s| (*s).to_owned()).collect();
            workbench.sign_in_with_provider("github-enterprise", scopes, cx)
        });
        self.commands.register("workbench.action.signOutOfGitHub", |workbench, _, _, cx| {
            let ids: Vec<String> = workbench
                .authentication
                .accounts
                .iter()
                .filter(|account| account.provider_id == "github")
                .map(|account| account.account_id.clone())
                .collect();
            if ids.is_empty() {
                return Outcome::done();
            }
            workbench.sign_out_accounts("github", ids, cx)
        });
        self.commands.register("workbench.action.manageAccounts", |workbench, _, window, cx| {
            workbench.show_manage_accounts_picker(window, cx);
            Outcome::done()
        });
        // `github-authentication` queries this before every login flow; OSS builds without a code exchange proxy return `undefined`.
        self.commands.register("workbench.getCodeExchangeProxyEndpoints", |_, _, _, _| Outcome::done());
    }

    pub(crate) fn accounts_hover_text(&self) -> String {
        if self.authentication.accounts.is_empty() {
            return "Accounts".to_owned();
        }
        let summary: Vec<String> = self
            .authentication
            .accounts
            .iter()
            .map(|account| format!("{} ({})", account.account_label, account.provider_label))
            .collect();
        format!("Accounts: {}", summary.join(", "))
    }

    pub(crate) fn sign_in_with_provider(&mut self, provider_id: &str, scopes: Vec<String>, cx: &mut Context<Self>) -> Outcome {
        let provider = provider_id.to_owned();
        let request = SessionRequest {
            provider: provider.clone(),
            scopes: json!(scopes),
            account: Value::Null,
            create: true,
            force_new: true,
            silent: false,
        };
        let (sender, receiver) = futures::channel::oneshot::channel();
        cx.spawn(async move |this, cx| {
            let result = get_session(&this, cx, request).await;
            match &result {
                Ok(session) if !session.is_null() => {
                    refresh_provider_accounts(this.clone(), provider, cx).await;
                }
                Err(error) => {
                    let message = error["message"].as_str().unwrap_or("GitHub sign-in failed.");
                    if !message.contains("Cancelled") {
                        let _ = this.update(cx, |workbench, cx| {
                            workbench.notify(Notification::new(Severity::Error, message));
                            cx.notify();
                        });
                    }
                }
                _ => {}
            }
            let _ = sender.send(result);
        })
        .detach();
        Outcome::Pending(receiver)
    }

    fn sign_out_accounts(&mut self, provider_id: &str, account_ids: Vec<String>, cx: &mut Context<Self>) -> Outcome {
        let provider = provider_id.to_owned();
        let session_ids: Vec<String> = self
            .authentication
            .accounts
            .iter()
            .filter(|account| account.provider_id == provider && account_ids.contains(&account.account_id))
            .flat_map(|account| account.session_ids.iter().cloned())
            .collect();
        let (sender, receiver) = futures::channel::oneshot::channel();
        cx.spawn(async move |this, cx| {
            for session_id in session_ids {
                let _ = host_call(&this, cx, "$removeSession", vec![json!(provider), json!(session_id)]).await;
            }
            refresh_provider_accounts(this, provider, cx).await;
            let _ = sender.send(Ok(Value::Null));
        })
        .detach();
        Outcome::Pending(receiver)
    }

    pub(crate) fn ensure_github_provider_activated(&mut self, cx: &mut Context<Self>) {
        if !self.authentication.providers.contains_key("github") {
            let activation = self.host.activate_by_event("onAuthenticationRequest:github");
            cx.background_executor()
                .spawn(async move {
                    let _ = activation.await;
                })
                .detach();
        }
    }

    fn has_github_enterprise(&self) -> bool {
        self.authentication.providers.contains_key("github-enterprise")
            || !self.setting("github-enterprise.uri").as_str().unwrap_or_default().trim().is_empty()
            || self.setting("github-enterprise.uris").as_array().is_some_and(|uris| !uris.is_empty())
    }

    fn accounts_menu_actions(&mut self) -> Vec<MenuAction> {
        let mut actions = Vec::new();
        let accounts = self.authentication.accounts.clone();
        for account in &accounts {
            let sign_out_id = format!("_accounts.signOut:{}:{}", account.provider_id, account.account_id);
            let provider = account.provider_id.clone();
            let account_id = account.account_id.clone();
            self.commands.register(&sign_out_id, move |workbench, _, _, cx| {
                workbench.sign_out_accounts(&provider, vec![account_id.clone()], cx)
            });
            actions.push(MenuAction::Submenu {
                title: format!("{} ({})", account.account_label, account.provider_label),
                actions: vec![MenuAction::Command {
                    id: sign_out_id,
                    title: "Sign Out".to_owned(),
                    enabled: true,
                    checked: false,
                    alt: None,
                }],
                checked: false,
            });
        }
        if !accounts.is_empty() {
            actions.push(MenuAction::Separator);
        }
        actions.push(MenuAction::Command {
            id: "workbench.action.signInWithGitHub".to_owned(),
            title: "Sign in with GitHub".to_owned(),
            enabled: true,
            checked: false,
            alt: None,
        });
        if self.has_github_enterprise() {
            actions.push(MenuAction::Command {
                id: "workbench.action.signInWithGitHubEnterprise".to_owned(),
                title: "Sign in with GitHub Enterprise".to_owned(),
                enabled: true,
                checked: false,
                alt: None,
            });
        }
        actions
    }

    pub(crate) fn show_accounts_menu(&mut self, anchor: Bounds<Pixels>, beside: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.ensure_github_provider_activated(cx);
        let actions = self.accounts_menu_actions();
        let context = self.key_context(window);
        if beside {
            self.show_context_menu_beside(actions, &context, anchor, window, cx);
        } else {
            self.show_context_menu_actions(actions, &context, anchor, Vec::new(), window, cx);
        }
    }

    fn show_manage_accounts_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.ensure_github_provider_activated(cx);
        let mut items = Vec::new();
        let mut choices: Vec<AccountPickerChoice> = Vec::new();
        for account in &self.authentication.accounts {
            let handle = choices.len() as i64;
            choices.push(AccountPickerChoice::SignOut(account.provider_id.clone(), account.account_id.clone()));
            items.push(Entry::Item(Item {
                handle,
                label: format!("Sign Out: {} ({})", account.account_label, account.provider_label),
                ..Item::default()
            }));
        }
        let github_handle = choices.len() as i64;
        choices.push(AccountPickerChoice::SignIn("github".to_owned()));
        items.push(Entry::Item(Item {
            handle: github_handle,
            label: "Sign in with GitHub".to_owned(),
            ..Item::default()
        }));
        if self.has_github_enterprise() {
            let ghe_handle = choices.len() as i64;
            choices.push(AccountPickerChoice::SignIn("github-enterprise".to_owned()));
            items.push(Entry::Item(Item {
                handle: ghe_handle,
                label: "Sign in with GitHub Enterprise".to_owned(),
                ..Item::default()
            }));
        }
        let mut input = QuickInput::new(0, Kind::QuickPick);
        input.placeholder = Some("Manage Accounts".into());
        input.set_items(items);
        let id = self.quick_inputs.add(input, crate::main_thread_quick_open::Owner::Accounts(choices));
        self.show_quick_input(id, window, cx);
        self.flush_quick_input_events(window, cx);
    }

    pub(crate) fn accounts_picker_event(&mut self, id: i64, event: Event, choices: Vec<AccountPickerChoice>, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            Event::Accept(_) => {
                let Some(&handle) = self.quick_inputs.get(id).and_then(|input| input.selected_handles().first().copied()).as_ref() else {
                    return;
                };
                self.hide_quick_input_by_id(id, window, cx);
                let Some(choice) = choices.get(handle as usize).cloned() else {
                    return;
                };
                match choice {
                    AccountPickerChoice::SignIn(provider_id) => {
                        let scopes = GITHUB_DEFAULT_SCOPES.iter().map(|s| (*s).to_owned()).collect();
                        let _ = self.sign_in_with_provider(&provider_id, scopes, cx);
                    }
                    AccountPickerChoice::SignOut(provider_id, account_id) => {
                        let _ = self.sign_out_accounts(&provider_id, vec![account_id], cx);
                    }
                }
            }
            Event::Hide => self.quick_inputs.remove(id),
            _ => {}
        }
    }
}

#[derive(Clone, Debug)]
pub enum AccountPickerChoice {
    SignIn(String),
    SignOut(String, String),
}

/// What a request asks the providers for.
enum Job {
    Accounts(String),
    Remove(String, String),
    Session(SessionRequest),
}

async fn perform(this: &WeakEntity<Workbench>, cx: &mut AsyncApp, job: Job) -> Result<Value, Value> {
    match job {
        Job::Accounts(id) => {
            let sessions = host_call(this, cx, "$getSessions", vec![json!(id), Value::Null, json!({})]).await?;
            Ok(json!(unique_accounts(&sessions)))
        }
        Job::Remove(id, session) => {
            host_call(this, cx, "$removeSession", vec![json!(id), json!(session)]).await?;
            Ok(Value::Null)
        }
        Job::Session(request) => get_session(this, cx, request).await,
    }
}

/// `$getSession`'s arguments: the provider, the scopes, and what the caller asked for.
struct SessionRequest {
    provider: String,
    scopes: Value,
    account: Value,
    create: bool,
    force_new: bool,
    silent: bool,
}

impl SessionRequest {
    fn new(args: &[Value]) -> Self {
        let arg = |index: usize| args.get(index).cloned().unwrap_or(Value::Null);
        let options = arg(4);
        // An option is `true` or an object of prompt details.
        let set = |key: &str| matches!(&options[key], Value::Bool(true) | Value::Object(_));
        // `scopeListOrRequest` is the scopes, or an object holding them.
        let scopes = match arg(1) {
            Value::Object(request) => request.get("scopes").cloned().unwrap_or(Value::Null),
            scopes => scopes,
        };
        SessionRequest {
            provider: arg(0).as_str().unwrap_or_default().to_owned(),
            scopes,
            account: options["account"].clone(),
            create: set("createIfNone"),
            force_new: set("forceNewSession"),
            silent: options["silent"] == true,
        }
    }
}

/// mainThreadAuthentication.ts `$getSession`: an existing session, else a new one when the caller allows it.
async fn get_session(this: &WeakEntity<Workbench>, cx: &mut AsyncApp, request: SessionRequest) -> Result<Value, Value> {
    let registered = this.update(cx, |workbench, _| workbench.authentication.providers.contains_key(&request.provider)).unwrap_or(false);
    if !registered {
        let provider = request.provider.clone();
        let activation = this.update(cx, |workbench, _| workbench.host.activate_by_event(&format!("onAuthenticationRequest:{provider}"))).map_err(|_| closed())?;
        let _ = activation.await;
        let registered = this.update(cx, |workbench, _| workbench.authentication.providers.contains_key(&request.provider)).unwrap_or(false);
        if !registered {
            return Err(error_value(&format!("No authentication provider '{}' is currently registered.", request.provider)));
        }
    }
    let options = json!({ "account": request.account });
    if !request.force_new {
        let sessions = host_call(this, cx, "$getSessions", vec![json!(request.provider), request.scopes.clone(), options.clone()]).await?;
        if let Some(session) = sessions.as_array().and_then(|sessions| sessions.first()) {
            return Ok(session.clone());
        }
        // Reuse an existing session whose scopes are a superset of what the caller asked for
        // (e.g. Copilot asking for `["user:email"]` when the user signed in with `["read:user", "user:email"]`).
        if let Some(requested) = request.scopes.as_array()
            && !requested.is_empty()
        {
            let all_sessions = host_call(this, cx, "$getSessions", vec![json!(request.provider), Value::Null, options.clone()]).await?;
            if let Some(session) = matching_superset_session(&all_sessions, requested) {
                return Ok(session);
            }
        }
    }
    if request.silent || !(request.create || request.force_new) {
        return Ok(Value::Null);
    }
    host_call(this, cx, "$createSession", vec![json!(request.provider), request.scopes, options]).await
}

/// One call to the `ExtHostAuthentication` proxy.
async fn host_call(this: &WeakEntity<Workbench>, cx: &mut AsyncApp, method: &'static str, args: Vec<Value>) -> Result<Value, Value> {
    let receiver = this.update(cx, |workbench, _| workbench.host.call(PROXY, method, args)).map_err(|_| closed())?;
    receiver.await.map_err(|_| error_value("The extension host exited."))?
}

fn closed() -> Value {
    error_value("The window was closed.")
}

fn matching_superset_session(sessions: &Value, requested_scopes: &[Value]) -> Option<Value> {
    let requested: Vec<&str> = requested_scopes.iter().filter_map(Value::as_str).collect();
    if requested.len() != requested_scopes.len() {
        return None;
    }
    sessions.as_array().into_iter().flatten().find(|session| {
        let Some(scopes) = session["scopes"].as_array() else { return false };
        requested.iter().all(|need| scopes.iter().any(|have| have.as_str() == Some(*need)))
    }).cloned()
}

fn parse_register_provider_args(args: &[Value]) -> (String, String) {
    if let Some(info) = args.first().and_then(Value::as_object) {
        let id = info.get("id").and_then(Value::as_str).unwrap_or_default().to_owned();
        let label = info.get("label").and_then(Value::as_str).unwrap_or(&id).to_owned();
        return (id, label);
    }
    let id = args.first().and_then(Value::as_str).unwrap_or_default().to_owned();
    let label = args.get(1).and_then(Value::as_str).unwrap_or(&id).to_owned();
    (id, label)
}

/// `$getAccounts`: the accounts of `sessions`, each once.
fn unique_accounts(sessions: &Value) -> Vec<Value> {
    let mut accounts: Vec<Value> = Vec::new();
    for session in sessions.as_array().into_iter().flatten() {
        let account = &session["account"];
        if account.is_object() && !accounts.iter().any(|known| known["id"] == account["id"]) {
            accounts.push(account.clone());
        }
    }
    accounts
}

fn group_provider_accounts(provider_id: &str, provider_label: &str, sessions: &Value) -> Vec<AuthAccount> {
    let mut grouped: Vec<AuthAccount> = Vec::new();
    for session in sessions.as_array().into_iter().flatten() {
        let Some(session_id) = session["id"].as_str() else { continue };
        let Some(account_id) = session["account"]["id"].as_str() else { continue };
        let account_label = session["account"]["label"].as_str().unwrap_or(account_id);
        if let Some(existing) = grouped.iter_mut().find(|entry| entry.account_id == account_id) {
            existing.session_ids.push(session_id.to_owned());
        } else {
            grouped.push(AuthAccount {
                provider_id: provider_id.to_owned(),
                provider_label: provider_label.to_owned(),
                account_id: account_id.to_owned(),
                account_label: account_label.to_owned(),
                session_ids: vec![session_id.to_owned()],
            });
        }
    }
    grouped
}

async fn refresh_provider_accounts(this: WeakEntity<Workbench>, provider_id: String, cx: &mut AsyncApp) {
    let Ok(sessions) = host_call(&this, cx, "$getSessions", vec![json!(provider_id), Value::Null, json!({})]).await else {
        return;
    };
    let _ = this.update(cx, |workbench, cx| {
        let label = workbench
            .authentication
            .providers
            .get(&provider_id)
            .map(|provider| provider.label.clone())
            .unwrap_or_else(|| provider_id.clone());
        let updated = group_provider_accounts(&provider_id, &label, &sessions);
        workbench.authentication.accounts.retain(|account| account.provider_id != provider_id);
        workbench.authentication.accounts.extend(updated);
        cx.notify();
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accounts_are_listed_once() {
        let sessions = json!([
            { "id": "1", "account": { "id": "a", "label": "ann" } },
            { "id": "2", "account": { "id": "a", "label": "ann" } },
            { "id": "3", "account": { "id": "b", "label": "bob" } },
            { "id": "4" },
        ]);
        assert_eq!(unique_accounts(&sessions), [json!({ "id": "a", "label": "ann" }), json!({ "id": "b", "label": "bob" })]);
    }

    #[test]
    fn a_request_reads_its_options_and_scopes() {
        let request = SessionRequest::new(&[json!("github"), json!(["user:email"]), json!("ext"), json!("Ext"), json!({ "createIfNone": { "detail": "x" }, "silent": false })]);
        assert_eq!((request.provider.as_str(), request.scopes, request.create, request.force_new, request.silent), ("github", json!(["user:email"]), true, false, false));
        let request = SessionRequest::new(&[json!("github"), json!({ "scopes": ["repo"] }), json!("ext"), json!("Ext"), json!({ "silent": true })]);
        assert_eq!((request.scopes, request.create, request.silent), (json!(["repo"]), false, true));
    }

    #[test]
    fn provider_accounts_group_session_ids_per_account() {
        let sessions = json!([
            { "id": "s1", "account": { "id": "u1", "label": "octocat" } },
            { "id": "s2", "account": { "id": "u1", "label": "octocat" } },
            { "id": "s3", "account": { "id": "u2", "label": "hubot" } },
            { "id": "s4" },
        ]);
        let grouped = group_provider_accounts("github", "GitHub", &sessions);
        assert_eq!(
            grouped,
            vec![
                AuthAccount {
                    provider_id: "github".into(),
                    provider_label: "GitHub".into(),
                    account_id: "u1".into(),
                    account_label: "octocat".into(),
                    session_ids: vec!["s1".into(), "s2".into()],
                },
                AuthAccount {
                    provider_id: "github".into(),
                    provider_label: "GitHub".into(),
                    account_id: "u2".into(),
                    account_label: "hubot".into(),
                    session_ids: vec!["s3".into()],
                },
            ]
        );
    }

    #[test]
    fn register_provider_parses_object_and_positional_args() {
        assert_eq!(
            parse_register_provider_args(&[json!({ "id": "github", "label": "GitHub", "supportsMultipleAccounts": true })]),
            ("github".into(), "GitHub".into())
        );
        assert_eq!(
            parse_register_provider_args(&[json!("github"), json!("GitHub")]),
            ("github".into(), "GitHub".into())
        );
    }

    #[test]
    fn superset_session_matches_requested_copilot_scopes() {
        let sessions = json!([
            { "id": "s1", "scopes": ["read:user", "user:email"], "account": { "id": "u1", "label": "octocat" } }
        ]);
        assert_eq!(matching_superset_session(&sessions, &[json!("user:email")]), Some(sessions[0].clone()));
        assert_eq!(matching_superset_session(&sessions, &[json!("read:user"), json!("user:email"), json!("repo")]), None);
    }
}
