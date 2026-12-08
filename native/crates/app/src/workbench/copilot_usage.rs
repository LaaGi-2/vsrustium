//! Status bar button (`$(copilot)`) and AI Usage Monitor modal backed by GitHub's
//! `https://api.github.com/copilot_internal/user` endpoint for the currently signed-in GitHub account.

use exthost::request::{Request, request};
use gpui::{AnyElement, ClickEvent, Context, FontWeight, Keystroke, MouseButton, Window, div, prelude::*, px, relative, rgba};
use serde_json::{Value, json};

use super::Workbench;
use crate::commands::Outcome;
use crate::main_thread_status_bar::{StatusEntry, set_or_update_entry};

const COPILOT_STATUS_ID: &str = "status.copilot.usage";
const COPILOT_USER_URL: &str = "https://api.github.com/copilot_internal/user";
const API_VERSION: &str = "2022-11-28";

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct QuotaItem {
    pub label: &'static str,
    pub entitlement: i64,
    pub remaining: i64,
    pub percent_remaining: f64,
    pub unlimited: bool,
    pub overage_count: i64,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct CopilotUsageSnapshot {
    pub account_label: String,
    pub plan: String,
    pub reset_date: Option<String>,
    pub quotas: Vec<QuotaItem>,
}

#[derive(Default)]
pub(crate) struct CopilotUsageModal {
    pub open: bool,
    pub loading: bool,
    pub snapshot: Option<CopilotUsageSnapshot>,
    pub error: Option<String>,
}

impl Workbench {
    pub(crate) fn register_copilot_usage_commands(&mut self) {
        self.commands.register("workbench.action.showCopilotUsage", |workbench, _, _, cx| {
            workbench.open_copilot_usage_modal(cx);
            Outcome::done()
        });
    }

    pub(crate) fn ensure_copilot_status_entry(&mut self, cx: &mut Context<Self>) {
        let entry = StatusEntry {
            entry_id: COPILOT_STATUS_ID.into(),
            extension_id: None,
            id: COPILOT_STATUS_ID.into(),
            name: "Copilot Usage".into(),
            text: "$(copilot)".into(),
            tooltip: Some("GitHub Copilot — Monitor AI Usage".into()),
            command: Some(json!({ "id": "workbench.action.showCopilotUsage", "title": "Monitor AI Usage" })),
            color: None,
            background_color: None,
            kind: None,
            align_left: false,
            priority: -f64::MAX + 1.,
            secondary: 0,
            show_progress: false,
        };
        set_or_update_entry(&mut self.status_entries, entry);
        cx.notify();
    }

    pub(crate) fn open_copilot_usage_modal(&mut self, cx: &mut Context<Self>) {
        self.copilot_usage.open = true;
        self.refresh_copilot_usage(cx);
    }

    pub(crate) fn close_copilot_usage_modal(&mut self, cx: &mut Context<Self>) {
        if self.copilot_usage.open {
            self.copilot_usage.open = false;
            cx.notify();
        }
    }

    pub(super) fn copilot_usage_key(&mut self, keystroke: &Keystroke, cx: &mut Context<Self>) -> bool {
        if !self.copilot_usage.open {
            return false;
        }
        if keystroke.key == "escape" && !keystroke.modifiers.modified() {
            self.close_copilot_usage_modal(cx);
            return true;
        }
        false
    }

    pub(crate) fn refresh_copilot_usage(&mut self, cx: &mut Context<Self>) {
        self.copilot_usage.loading = true;
        self.copilot_usage.error = None;
        self.ensure_github_provider_activated(cx);
        cx.notify();

        let weak = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            let receiver = weak
                .update(cx, |workbench, _| {
                    workbench.host.call("ExtHostAuthentication", "$getSessions", vec![json!("github"), Value::Null, json!({})])
                })
                .ok();
            let sessions = match receiver {
                Some(receiver) => receiver.await.ok().and_then(|res| res.ok()),
                None => None,
            };
            let picked = sessions
                .as_ref()
                .and_then(Value::as_array)
                .and_then(|list| {
                    list.iter().find_map(|session| {
                        let token = session["accessToken"].as_str().filter(|t| !t.is_empty())?.to_owned();
                        let label = session["account"]["label"].as_str().unwrap_or("GitHub User").to_owned();
                        Some((label, token))
                    })
                });
            let Some((account_label, token)) = picked else {
                let _ = weak.update(cx, |workbench, cx| {
                    workbench.copilot_usage.loading = false;
                    workbench.copilot_usage.snapshot = None;
                    workbench.copilot_usage.error = Some("Not signed in to GitHub. Sign in to monitor your Copilot AI usage.".into());
                    cx.notify();
                });
                return;
            };

            let fetched = cx
                .background_executor()
                .spawn(async move { fetch_copilot_user_info(&account_label, &token) })
                .await;
            let _ = weak.update(cx, |workbench, cx| {
                workbench.copilot_usage.loading = false;
                match fetched {
                    Ok(snapshot) => {
                        workbench.copilot_usage.snapshot = Some(snapshot);
                        workbench.copilot_usage.error = None;
                    }
                    Err(error) => {
                        workbench.copilot_usage.error = Some(error);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn copilot_usage_widget(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.copilot_usage.open {
            return None;
        }
        let fg = self.color("editorWidget.foreground");
        let muted = self.color("descriptionForeground");
        let bg = self.color("editorWidget.background");
        let border = self.color("widget.border");
        let track_bg = self.theme.color("scrollbarSlider.background").unwrap_or(rgba(0x80808033).into());
        let accent = self.color("progressBar.background");
        let warn = self.color("editorWarning.foreground");
        let err_bg = self.color("inputValidation.errorBackground");
        let err_border = self.color("inputValidation.errorBorder");

        let snapshot = self.copilot_usage.snapshot.as_ref();
        let plan_badge = snapshot.map(|s| {
            div()
                .px(px(6.))
                .py(px(1.))
                .rounded(px(4.))
                .bg(self.color("badge.background"))
                .text_color(self.color("badge.foreground"))
                .text_size(px(11.))
                .font_weight(FontWeight::MEDIUM)
                .child(s.plan.clone())
        });

        let account_row = snapshot.map(|s| {
            div()
                .flex()
                .items_center()
                .gap(px(6.))
                .text_size(px(12.))
                .text_color(muted)
                .child(self.icon("account", 14., 14., muted))
                .child(format!("Signed in as {}", s.account_label))
        });

        let mut body = div().flex().flex_col().gap(px(12.));
        if self.copilot_usage.loading && snapshot.is_none() {
            body = body.child(div().text_size(px(12.)).text_color(muted).child("Fetching AI usage from GitHub..."));
        }
        if let Some(error) = &self.copilot_usage.error {
            body = body.child(
                div()
                    .p(px(10.))
                    .rounded(px(4.))
                    .border_1()
                    .border_color(err_border)
                    .bg(err_bg)
                    .text_size(px(12.))
                    .child(error.clone()),
            );
        }
        if let Some(snapshot) = snapshot {
            if snapshot.quotas.is_empty() {
                body = body.child(div().text_size(px(12.)).text_color(muted).child("No quota snapshots returned for this account."));
            } else {
                for item in &snapshot.quotas {
                    let summary = if item.unlimited {
                        "Unlimited".to_owned()
                    } else {
                        let used = (item.entitlement - item.remaining).max(0);
                        format!("{used} / {} used ({:.0}% left)", item.entitlement, item.percent_remaining.clamp(0., 100.))
                    };
                    let used_fraction = if item.unlimited {
                        0.0
                    } else {
                        (1.0 - (item.percent_remaining / 100.0) as f32).clamp(0.0, 1.0)
                    };
                    let bar_color = if !item.unlimited && item.percent_remaining < 15.0 { warn } else { accent };
                    let mut card = div()
                        .flex()
                        .flex_col()
                        .gap(px(5.))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .text_size(px(12.))
                                .child(div().font_weight(FontWeight::MEDIUM).child(item.label))
                                .child(div().text_color(muted).child(summary)),
                        );
                    if !item.unlimited {
                        card = card.child(
                            div()
                                .h(px(6.))
                                .w_full()
                                .rounded(px(3.))
                                .overflow_hidden()
                                .bg(track_bg)
                                .child(div().h_full().w(relative(used_fraction)).rounded(px(3.)).bg(bar_color)),
                        );
                    }
                    if item.overage_count > 0 {
                        card = card.child(div().text_size(px(11.)).text_color(warn).child(format!("Overage requests: {}", item.overage_count)));
                    }
                    body = body.child(card);
                }
            }
            if let Some(reset) = &snapshot.reset_date {
                body = body.child(div().pt(px(2.)).text_size(px(11.)).text_color(muted).child(format!("Quota resets on {reset}")));
            }
        }

        let button = |id: &'static str, label: &'static str, primary: bool| {
            let (btn_bg, btn_fg, hover_bg) = if primary {
                (self.color("button.background"), self.color("button.foreground"), self.color("button.hoverBackground"))
            } else {
                (self.color("button.secondaryBackground"), self.color("button.secondaryForeground"), self.color("button.secondaryHoverBackground"))
            };
            div()
                .id(id)
                .px(px(12.))
                .py(px(5.))
                .rounded(px(4.))
                .bg(btn_bg)
                .text_color(btn_fg)
                .text_size(px(12.))
                .cursor_pointer()
                .hover(move |b| b.bg(hover_bg))
                .child(label)
        };

        let mut footer = div().flex().items_center().justify_end().gap(px(8.)).pt(px(6.));
        if snapshot.is_none() && self.copilot_usage.error.is_some() {
            footer = footer.child(
                button("copilot-usage-signin", "Sign in with GitHub", true)
                    .on_click(cx.listener(|workbench, _: &ClickEvent, window, cx| {
                        workbench.close_copilot_usage_modal(cx);
                        let _ = workbench.execute_command("workbench.action.signInWithGitHub", Vec::new(), window, cx);
                    })),
            );
        }
        footer = footer
            .child(
                button("copilot-usage-refresh", if self.copilot_usage.loading { "Refreshing..." } else { "Refresh" }, false)
                    .on_click(cx.listener(|workbench, _: &ClickEvent, _, cx| workbench.refresh_copilot_usage(cx))),
            )
            .child(
                button("copilot-usage-close", "Close", snapshot.is_some())
                    .on_click(cx.listener(|workbench, _: &ClickEvent, _, cx| workbench.close_copilot_usage_modal(cx))),
            );

        let modal = div()
            .id("copilot-usage-modal")
            .w(px(460.))
            .p(px(16.))
            .flex()
            .flex_col()
            .gap(px(12.))
            .rounded(px(8.))
            .border_1()
            .border_color(border)
            .bg(bg)
            .text_color(fg)
            .shadow_lg()
            .occlude()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(self.icon("copilot", 18., 18., fg))
                            .child(div().text_size(px(14.)).font_weight(FontWeight::SEMIBOLD).child("GitHub Copilot Usage"))
                            .children(plan_badge),
                    )
                    .child(
                        self.icon("close", 20., 16., fg)
                            .id("copilot-usage-x")
                            .rounded(px(4.))
                            .cursor_pointer()
                            .hover(|b| b.bg(self.color("toolbar.hoverBackground")))
                            .on_click(cx.listener(|workbench, _: &ClickEvent, _, cx| workbench.close_copilot_usage_modal(cx))),
                    ),
            )
            .children(account_row)
            .child(body)
            .child(footer);

        Some(
            div()
                .id("copilot-usage-backdrop")
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .bg(rgba(0x00000066))
                .on_mouse_down(MouseButton::Left, cx.listener(|workbench, _, _, cx| workbench.close_copilot_usage_modal(cx)))
                .child(modal)
                .into_any_element(),
        )
    }
}

fn fetch_copilot_user_info(account_label: &str, token: &str) -> Result<CopilotUsageSnapshot, String> {
    let auth = format!("token {token}");
    let headers = [
        ("Accept", "application/vnd.github+json"),
        ("Authorization", auth.as_str()),
        ("User-Agent", "VSRustium"),
        ("X-GitHub-Api-Version", API_VERSION),
    ];
    let response = request(&Request { headers: &headers, ..Request::get(COPILOT_USER_URL) })
        .map_err(|error| format!("Failed to reach GitHub Copilot API: {error}"))?;
    if !response.is_success() {
        return Err(format!("GitHub Copilot API returned HTTP {}", response.status));
    }
    let body = response.as_json().map_err(|error| format!("Invalid Copilot API response: {error}"))?;
    Ok(parse_copilot_user_info(account_label, &body))
}

pub(crate) fn parse_copilot_user_info(account_label: &str, body: &Value) -> CopilotUsageSnapshot {
    let plan = match body["copilot_plan"].as_str().unwrap_or("unknown") {
        "free" => "Copilot Free".to_owned(),
        "individual" | "individual_pro" => "Copilot Pro".to_owned(),
        "business" => "Copilot Business".to_owned(),
        "enterprise" => "Copilot Enterprise".to_owned(),
        other => format!("Copilot ({other})"),
    };
    let reset_date = body["quota_reset_date"]
        .as_str()
        .or_else(|| body["quota_reset_date_utc"].as_str())
        .map(|date| date.split('T').next().unwrap_or(date).to_owned());
    let snapshots = &body["quota_snapshots"];
    let mut quotas = Vec::new();
    for (key, label) in [
        ("completions", "Inline Suggestions"),
        ("chat", "Chat"),
        ("premium_interactions", "Premium Requests"),
    ] {
        let entry = &snapshots[key];
        if !entry.is_object() {
            continue;
        }
        quotas.push(QuotaItem {
            label,
            entitlement: entry["entitlement"].as_i64().unwrap_or(0),
            remaining: entry["remaining"].as_i64().unwrap_or(0),
            percent_remaining: entry["percent_remaining"].as_f64().unwrap_or(0.),
            unlimited: entry["unlimited"] == true,
            overage_count: entry["overage_count"].as_i64().unwrap_or(0),
        });
    }
    CopilotUsageSnapshot {
        account_label: account_label.to_owned(),
        plan,
        reset_date,
        quotas,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_copilot_user_quota_snapshots() {
        let body = json!({
            "copilot_plan": "free",
            "quota_reset_date": "2026-12-31T00:00:00Z",
            "quota_snapshots": {
                "completions": {
                    "entitlement": 2000,
                    "remaining": 1500,
                    "percent_remaining": 75.0,
                    "unlimited": false,
                    "overage_count": 0
                },
                "chat": {
                    "entitlement": 50,
                    "remaining": 50,
                    "percent_remaining": 100.0,
                    "unlimited": false,
                    "overage_count": 0
                },
                "premium_interactions": {
                    "entitlement": 0,
                    "remaining": 0,
                    "percent_remaining": 100.0,
                    "unlimited": true,
                    "overage_count": 0
                }
            }
        });
        let snapshot = parse_copilot_user_info("octocat", &body);
        assert_eq!(snapshot.account_label, "octocat");
        assert_eq!(snapshot.plan, "Copilot Free");
        assert_eq!(snapshot.reset_date.as_deref(), Some("2026-12-31"));
        assert_eq!(snapshot.quotas.len(), 3);
        assert_eq!(snapshot.quotas[0].label, "Inline Suggestions");
        assert_eq!((snapshot.quotas[0].entitlement, snapshot.quotas[0].remaining), (2000, 1500));
        assert!(snapshot.quotas[2].unlimited);
    }
}
