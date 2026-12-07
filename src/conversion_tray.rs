//! Progress and actions for conversions in the Windows notification area.
use crate::{i18n::tr, trf};
use std::sync::mpsc;

#[cfg(windows)]
mod native;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Open,
    Cancel,
}

#[derive(Clone, Debug, PartialEq)]
pub struct View {
    pub title: String,
    pub details: String,
    pub fraction: Option<f32>,
    pub open: Option<String>,
    pub cancel: Option<String>,
}

impl View {
    pub fn conversion(name: &str, message: &str, fraction: Option<f32>, cancelling: bool) -> Self {
        let fraction = fraction.filter(|&value| value.is_finite() && value > 0.0);
        let fraction = fraction.map(|value| value.clamp(0.0, 0.99));
        let progress = fraction.map(|value| format!("{:.0}%", (value * 100.0).floor()));
        let message = if cancelling {
            tr("Annullamento in corso…", "Cancelling…")
        } else {
            message
        };
        let details = if let Some(progress) = &progress {
            format!("{progress} · {message}")
        } else {
            message.to_owned()
        };
        // Keep the percentage or active state at the beginning of the tooltip.
        let title = format!(
            "Convert Here · {} · {name}",
            progress
                .as_deref()
                .filter(|_| !cancelling)
                .unwrap_or(message),
        );
        Self {
            title,
            details: format!("{details} — {name}"),
            fraction,
            open: Some(tr("Mostra conversione", "Show conversion").into()),
            cancel: (!cancelling).then(|| tr("Annulla conversione", "Cancel conversion").into()),
        }
    }

    pub fn batch(
        name: &str,
        message: &str,
        fraction: Option<f32>,
        index: usize,
        total: usize,
        cancelling: bool,
    ) -> Self {
        if total <= 1 {
            return Self::conversion(name, message, fraction, cancelling);
        }
        let name = trf!(
            "File {index} di {total} · {name}",
            "File {index} of {total} · {name}"
        );
        let mut view = Self::conversion(&name, message, fraction, cancelling);
        if !cancelling {
            view.cancel = Some(tr("Annulla il gruppo", "Cancel batch").into());
        }
        view
    }
}

/// Each active conversion (or batch) keeps its own icon and action channel.
/// Dropping the handle removes the icon when the operation reaches a terminal state.
pub struct Tray {
    #[cfg(windows)]
    native: Option<native::NativeTray>,
    events: Option<mpsc::Receiver<Action>>,
}

impl Tray {
    pub fn inactive() -> Self {
        Self {
            #[cfg(windows)]
            native: None,
            events: None,
        }
    }

    pub fn new() -> Self {
        #[cfg(windows)]
        {
            let (send, receive) = mpsc::channel();
            if let Ok(native) = native::NativeTray::spawn(send) {
                return Self {
                    native: Some(native),
                    events: Some(receive),
                };
            }
        }
        Self::inactive()
    }

    /// Keep processing actions even if the source window is minimized.
    pub fn with_actions(mut handler: impl FnMut(Action) + Send + 'static) -> Self {
        let mut tray = Self::new();
        if let Some(events) = tray.events.take() {
            let _ = std::thread::Builder::new()
                .name("conversion-tray-actions".into())
                .spawn(move || {
                    for action in events {
                        handler(action);
                    }
                });
        }
        tray
    }

    pub fn set(&mut self, view: Option<View>) {
        #[cfg(windows)]
        if let Some(native) = &self.native {
            native.update(view);
            return;
        }
        let _ = view;
    }

    pub fn take_action(&self) -> Option<Action> {
        self.events.as_ref()?.try_recv().ok()
    }
}

impl Default for Tray {
    fn default() -> Self {
        Self::new()
    }
}
