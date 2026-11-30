use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::{App, Hsla, Role, SharedString, TestSupportExt as _, Window, div, px};
use parabolica_provider_contracts::account::{AccountProblem, Connection, SessionKind};
use parabolica_provider_contracts::auth::AuthorizationError;
use parabolica_provider_contracts::capabilities::{Reachability, Restriction};
use parabolica_provider_contracts::error::{ProviderError, ProviderErrorKind};
use parabolica_provider_contracts::service::ServiceId;

use super::AccountView;
use super::youtube::{self, YouTubePanel};

/// Account cards in Settings › Sources & output.
#[derive(IntoElement)]
pub struct AccountsSettings;

impl RenderOnce for AccountsSettings {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let cards: Vec<_> = super::views(cx)
            .into_iter()
            .map(|view| card(view, window, cx))
            .collect();
        v_flex().id("accounts").gap_4().children(cards)
    }
}

fn card(view: AccountView, window: &mut Window, cx: &mut App) -> impl IntoElement + use<> {
    let service = view.status.service;
    let key = service.key();
    let id = |part: &str| SharedString::from(format!("account-{key}-{part}"));
    let player = (service == ServiceId::YOUTUBE_MUSIC && youtube::is_available(cx)).then(|| {
        window.use_keyed_state("youtube-player-panel", cx, |window, cx| {
            YouTubePanel::new(window, cx)
        })
    });
    let theme = cx.theme();
    let (icon, state, color) = state(&view, cx);
    let account_name = view
        .status
        .connection
        .account()
        .map(|account| account.display_name.clone());
    let summary: SharedString = match &account_name {
        Some(name) => format!("{name} · {state}").into(),
        None => state.clone(),
    };
    let profile = view.session_kind == SessionKind::BrowserProfile;
    let hint = if !view.can_sign_in && !view.status.signing_in {
        Some("Sign-in is not available in this build.")
    } else if profile
        && view.status.connection == Connection::SignedOut
        && !view.status.signing_in
        && !view.status.checking
    {
        Some("Connect opens Google's sign-in page in a separate window.")
    } else {
        None
    };
    let hint_id = if view.can_sign_in {
        id("sign-in-hint")
    } else {
        id("sign-in-unavailable")
    };

    v_flex()
        .id(id("card"))
        .test_support()
        .role(Role::Group)
        .aria_label(service.name())
        .p_5()
        .gap_3()
        .rounded(px(12.))
        .border_1()
        .border_color(theme.border)
        .bg(theme.popover)
        .child(
            h_flex()
                .gap_3()
                .child(
                    div()
                        .id(id("title"))
                        .role(Role::Heading)
                        .aria_level(2)
                        .aria_label(service.name())
                        .text_size(px(22.))
                        .font_semibold()
                        .child(service.name()),
                )
                .when(service == ServiceId::YOUTUBE_MUSIC, |this| {
                    this.child(Tag::secondary().outline().small().child("Experimental"))
                })
                .child(div().flex_1())
                .children(actions(&view)),
        )
        .child(
            h_flex()
                .id(id("status"))
                .test_support()
                .role(Role::Label)
                .aria_value(summary)
                .gap_2()
                .text_color(theme.muted_foreground)
                .child(Icon::new(icon).text_color(color))
                .when_some(account_name, |this, name| {
                    this.child(div().text_color(theme.foreground).child(name))
                        .child("·")
                })
                .child(div().text_color(color).child(state)),
        )
        .when_some(hint, |this, text| {
            this.child(
                div()
                    .id(hint_id)
                    .test_support()
                    .role(Role::Label)
                    .aria_value(text)
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(text),
            )
        })
        .when_some(
            view.status
                .problem
                .as_ref()
                .map(|problem| describe(problem, view.session_kind)),
            |this, text| {
                this.child(
                    h_flex()
                        .id(id("problem"))
                        .test_support()
                        .role(Role::Status)
                        .aria_label(text.clone())
                        .gap_2()
                        .text_sm()
                        .text_color(theme.warning)
                        .child(Icon::new(IconName::TriangleAlert))
                        .child(text),
                )
            },
        )
        .children(player)
}

fn state(view: &AccountView, cx: &App) -> (IconName, SharedString, Hsla) {
    let theme = cx.theme();
    let profile = view.session_kind == SessionKind::BrowserProfile;
    if view.status.signing_in {
        let text = if profile {
            "Sign in in the YouTube Music window"
        } else {
            "Continue in your browser"
        };
        return (IconName::LoaderCircle, text.into(), theme.foreground);
    }
    if view.status.checking {
        return (
            IconName::LoaderCircle,
            "Checking sign-in".into(),
            theme.muted_foreground,
        );
    }
    match &view.status.reachability {
        Reachability::Online => {}
        Reachability::Offline => {
            return (IconName::TriangleAlert, "Offline".into(), theme.warning);
        }
        Reachability::Restricted(restriction) => {
            let text = match restriction {
                Restriction::Region => "Not available in this region".to_owned(),
                Restriction::RateLimited { .. } => "Rate limited".to_owned(),
                Restriction::Blocked(reason) => format!("Unavailable: {reason}"),
            };
            return (IconName::TriangleAlert, text.into(), theme.warning);
        }
    }
    match view.status.connection {
        Connection::Connected(_) => (IconName::CircleCheck, "Connected".into(), theme.success),
        Connection::Expired(_) => (
            IconName::TriangleAlert,
            "Session expired".into(),
            theme.warning,
        ),
        Connection::SignedOut => (
            IconName::CircleUser,
            "Not connected".into(),
            theme.muted_foreground,
        ),
    }
}

fn actions(view: &AccountView) -> Vec<Button> {
    let service = view.status.service;
    let key = service.key();
    let id = |part: &str| SharedString::from(format!("account-{key}-{part}"));

    if view.status.signing_in {
        return vec![
            Button::new(id("cancel"))
                .outline()
                .label("Cancel")
                .on_click(move |_, _, cx| super::cancel_sign_in(service, cx)),
        ];
    }
    let busy = view.connecting || view.disconnecting || view.status.checking;
    let connect = |label: &'static str| {
        Button::new(id("connect"))
            .primary()
            .label(label)
            .loading(view.connecting)
            .disabled(!view.can_sign_in || busy)
            .on_click(move |_, _, cx| super::connect(service, cx))
    };
    let disconnect = Button::new(id("disconnect"))
        .outline()
        .label("Disconnect")
        .loading(view.disconnecting)
        .disabled(busy)
        .on_click(move |_, _, cx| super::disconnect(service, cx));
    let mut buttons = match view.status.connection {
        Connection::SignedOut => vec![connect("Connect")],
        Connection::Expired(_) => vec![connect("Reconnect"), disconnect],
        Connection::Connected(_) => vec![disconnect],
    };
    let unsure = view.status.reachability != Reachability::Online
        || matches!(view.status.problem, Some(AccountProblem::Restore(_)));
    if view.session_kind == SessionKind::BrowserProfile && unsure {
        buttons.insert(
            0,
            Button::new(id("check"))
                .ghost()
                .label("Check again")
                .loading(view.status.checking)
                .disabled(busy)
                .on_click(move |_, _, cx| super::check(service, cx)),
        );
    }
    buttons
}

fn describe(problem: &AccountProblem, kind: SessionKind) -> SharedString {
    match problem {
        AccountProblem::Restore(error) if kind == SessionKind::BrowserProfile => format!(
            "The {} session could not be checked: {}.",
            error.service, error.kind
        ),
        AccountProblem::Restore(error) => {
            format!("The saved sign-in could not be read: {}.", error.kind)
        }
        AccountProblem::Remember(error) => format!(
            "Connected. The account reference could not be saved, so a reconnect cannot confirm \
             the account: {}.",
            error.kind
        ),
        AccountProblem::SignIn(ProviderError {
            kind: ProviderErrorKind::Authorization(AuthorizationError::WrongAccount),
            ..
        }) if kind == SessionKind::BrowserProfile => {
            "Sign-in used a different account, so it was signed out. Disconnect first to switch \
             accounts."
                .to_owned()
        }
        AccountProblem::SignIn(ProviderError {
            kind: ProviderErrorKind::Authorization(AuthorizationError::WrongAccount),
            ..
        }) => "Sign-in used a different account. Disconnect first to switch accounts.".to_owned(),
        AccountProblem::SignIn(error) => format!("Sign-in failed: {}.", error.kind),
        AccountProblem::Remove(
            error @ ProviderError {
                kind: ProviderErrorKind::Credential(_),
                ..
            },
        ) if kind == SessionKind::BrowserProfile => format!(
            "The {} profile was cleared, but the saved account could not be removed: {}. \
             Disconnect again to finish.",
            error.service, error.kind
        ),
        AccountProblem::Remove(error) if kind == SessionKind::BrowserProfile => format!(
            "Still connected. The {} profile could not be cleared: {}.",
            error.service, error.kind
        ),
        AccountProblem::Remove(error) => format!(
            "Still connected. The saved sign-in could not be removed: {}.",
            error.kind
        ),
        AccountProblem::Revoke(error) => format!(
            "Signed out on this PC. {} did not confirm revoking access: {}.",
            error.service, error.kind
        ),
    }
    .into()
}
