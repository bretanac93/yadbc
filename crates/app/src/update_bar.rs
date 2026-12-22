//! The bar that offers a new release, and installs it where the app can.

use std::time::Duration;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::clipboard::Clipboard;
use gpui_kit::component::{ActiveTheme as _, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use yadbc_core::settings;
use yadbc_core::update::{self, Install, Installed, Setup};

/// Where an offered update stands.
#[derive(Clone, Debug, PartialEq)]
pub enum Update {
    Available { version: String, how: Install },
    Installing { version: String },
    /// The Windows installer is ready, but needs the app to quit, which has to wait.
    Downloaded { version: String, setup: Setup },
    /// Installed; it runs once the app restarts.
    Installed { version: String, restart: std::path::PathBuf },
    Failed { version: String, error: String },
}

impl Update {
    fn version(&self) -> &str {
        match self {
            Update::Available { version, .. }
            | Update::Installing { version }
            | Update::Downloaded { version, .. }
            | Update::Installed { version, .. }
            | Update::Failed { version, .. } => version,
        }
    }

    /// What the bar says.
    pub fn message(&self) -> String {
        match self {
            Update::Available { version, how: Install::Managed(command) } => {
                format!("yadbc {version} is available. Update it with: {command}")
            }
            Update::Available { version, .. } => format!("yadbc {version} is available."),
            Update::Installing { version } => format!("Updating to yadbc {version}…"),
            Update::Downloaded { version, .. } => format!("yadbc {version} is downloaded. Finish what's open, then install it."),
            Update::Installed { version, .. } => format!("yadbc {version} is installed. Restart to use it."),
            Update::Failed { version, error } => format!("Couldn't update to yadbc {version}: {error}"),
        }
    }
}

/// Checks for a new release after start, then once a day, unless Settings
/// turned it off. A version dismissed with Later isn't offered again this run.
pub fn watch(window: &mut Window, cx: &mut Context<crate::Shell>) {
    cx.spawn_in(window, async move |this, cx| {
        cx.background_executor().timer(Duration::from_secs(5)).await;
        loop {
            let found = cx
                .background_executor()
                .spawn(async {
                    if !settings::load(&settings::default_path()).check_updates {
                        return None;
                    }
                    match update::latest() {
                        Ok(latest) => update::newer(update::CURRENT, &latest).map(|v| (v, update::this_install())),
                        Err(e) => {
                            crate::report(format!("couldn't check for updates: {e}"));
                            None
                        }
                    }
                })
                .await;
            let alive = this.update(cx, |shell, cx| {
                if let Some((version, how)) = found
                    && shell.update.is_none()
                    && shell.dismissed_update.as_deref() != Some(version.as_str())
                {
                    shell.update = Some(Update::Available { version, how });
                    cx.notify();
                }
            });
            if alive.is_err() {
                break;
            }
            cx.background_executor().timer(Duration::from_secs(24 * 60 * 60)).await;
        }
    })
    .detach();
}

/// Hands over to the installer, unless quitting now would lose something:
/// a transaction may have begun during the download.
fn set_up(shell: &mut crate::Shell, version: String, setup: Setup, window: &mut Window, cx: &mut Context<crate::Shell>) {
    shell.update = Some(if !shell.can_quit(window, cx) {
        Update::Downloaded { version, setup }
    } else {
        match setup.start() {
            Ok(()) => return cx.quit(),
            Err(error) => Update::Failed { version, error },
        }
    });
    cx.notify();
}

fn install(shell: &mut crate::Shell, window: &mut Window, cx: &mut Context<crate::Shell>) {
    let Some(Update::Available { version, how }) = shell.update.clone() else { return };
    shell.update = Some(Update::Installing { version: version.clone() });
    cx.notify();
    cx.spawn_in(window, async move |this, cx| {
        let done = cx.background_executor().spawn({
            let version = version.clone();
            async move { update::install(&how, &version) }
        });
        let done = done.await;
        let _ = this.update_in(cx, |shell, window, cx| {
            shell.update = match done {
                Ok(Installed::Restart(restart)) => Some(Update::Installed { version, restart }),
                Ok(Installed::Setup(setup)) => return set_up(shell, version, setup, window, cx),
                Err(error) => {
                    crate::report(format!("couldn't update to {version}: {error}"));
                    Some(Update::Failed { version, error })
                }
            };
            cx.notify();
        });
    })
    .detach();
}

/// The bar, while there's an update to show.
pub fn render(update: &Update, cx: &mut Context<crate::Shell>) -> impl IntoElement {
    let version = update.version().to_string();
    let notes = {
        let url = update::notes_url(&version);
        Button::new("update-notes").ghost().small().label("What's new").on_click(move |_, _, cx| cx.open_url(&url))
    };
    let later = Button::new("update-later").ghost().small().label("Later").on_click(cx.listener(move |shell, _, _, cx| {
        shell.dismissed_update = Some(version.clone());
        shell.update = None;
        cx.notify();
    }));
    let main: Option<AnyElement> = match update {
        Update::Available { how, .. } if how.automatic() => Some(
            Button::new("update-install")
                .primary()
                .small()
                .label("Update and restart")
                .on_click(cx.listener(|shell, _, window, cx| {
                    if shell.can_quit(window, cx) {
                        install(shell, window, cx);
                    }
                }))
                .into_any_element(),
        ),
        Update::Available { how: Install::Managed(command), .. } => {
            Some(Clipboard::new("update-command").value(*command).into_any_element())
        }
        Update::Downloaded { version, setup } => {
            let (version, setup) = (version.clone(), setup.clone());
            Some(
                Button::new("update-set-up")
                    .primary()
                    .small()
                    .label("Install and restart")
                    .on_click(cx.listener(move |shell, _, window, cx| set_up(shell, version.clone(), setup.clone(), window, cx)))
                    .into_any_element(),
            )
        }
        Update::Installed { restart, .. } => {
            let restart = restart.clone();
            Some(
                Button::new("update-restart")
                    .primary()
                    .small()
                    .label("Restart now")
                    .on_click(cx.listener(move |shell, _, window, cx| {
                        if !shell.can_quit(window, cx) {
                            return;
                        }
                        match update::spawn_detached(&mut std::process::Command::new(&restart)) {
                            Ok(()) => cx.quit(),
                            Err(e) => crate::report(format!("couldn't restart {}: {e}", restart.display())),
                        }
                    }))
                    .into_any_element(),
            )
        }
        _ => None,
    };
    let busy = matches!(update, Update::Installing { .. });
    div()
        .flex()
        .items_center()
        .gap_2()
        .px_3()
        .py_1()
        .bg(cx.theme().secondary)
        .border_b_1()
        .border_color(cx.theme().border)
        .text_sm()
        .child(div().flex_1().child(update.message()))
        .children(main)
        .child(notes)
        .when(!busy, |bar| bar.child(later))
}

#[cfg(test)]
mod tests {
    // Not super::*: gpui's own `test` macro would replace the standard one.
    use super::{Install, Update};

    #[test]
    fn the_bar_says_who_updates_this_copy() {
        let available = |how| Update::Available { version: "1.2.0".into(), how };
        assert_eq!(available(Install::Script { prefix: None }).message(), "yadbc 1.2.0 is available.");
        assert_eq!(
            available(Install::Managed("scoop update yadbc")).message(),
            "yadbc 1.2.0 is available. Update it with: scoop update yadbc"
        );
        let failed = Update::Failed { version: "1.2.0".into(), error: "download failed: timeout".into() };
        assert_eq!(failed.message(), "Couldn't update to yadbc 1.2.0: download failed: timeout");
    }
}
