// SPDX-License-Identifier: AGPL-3.0-or-later
//! A test subscriber that keeps the fields of each log line written while it is the default
//! (`tracing::subscriber::with_default`).

use std::sync::Mutex;

/// The messages and fields of the log lines written while a test runs, one string per line:
/// ` name=value` for each field, the message as ` message=text`.
#[derive(Default)]
pub struct Lines(Mutex<Vec<String>>);

impl Lines {
    /// The lines written so far.
    pub fn taken(&self) -> Vec<String> {
        self.0.lock().expect("lines").clone()
    }
}

impl tracing::Subscriber for Lines {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        struct Text(String);
        impl tracing::field::Visit for Text {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                self.0.push_str(&format!(" {}={value:?}", field.name()));
            }
        }
        let mut text = Text(String::new());
        event.record(&mut text);
        if let Ok(mut lines) = self.0.lock() {
            lines.push(text.0);
        }
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}
