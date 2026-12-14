//! The Herdr TUI socket API: payload decoding.
//!
//! `pane.read` with `source: visible` and `format: ansi` returns one
//! complete formatted viewport. Each read becomes a fresh grid; nothing is
//! carried from one read to the next.

use serde::Deserialize;

use super::{ProgramRecord, ProviderError, Records, Status, bounded_label};
use crate::screen::Screen;

#[derive(Debug, Deserialize)]
pub struct Reply<T> {
    pub result: Option<T>,
    pub error: Option<ErrorBody>,
}

#[derive(Debug, Deserialize)]
pub struct ErrorBody {
    pub code: String,
}

#[derive(Debug, Deserialize)]
pub struct ReadResult {
    pub read: Read,
}

#[derive(Debug, Deserialize)]
pub struct Read {
    pub text: String,
    #[serde(default)]
    pub truncated: bool,
}

#[derive(Debug, Deserialize)]
pub struct PaneResult {
    pub pane: Pane,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Pane {
    pub pane_id: String,
    pub terminal_id: String,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default)]
    pub agent_status: Option<String>,
    #[serde(default)]
    pub scroll: Option<Scroll>,
}

#[derive(Clone, Copy, Debug, Deserialize)]
pub struct Scroll {
    pub viewport_rows: u64,
}

#[derive(Debug, Deserialize)]
pub struct LayoutResult {
    pub layout: Layout,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Layout {
    pub panes: Vec<LayoutPane>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct LayoutPane {
    pub pane_id: String,
    pub rect: Rect,
}

#[derive(Clone, Copy, Debug, Deserialize)]
pub struct Rect {
    pub width: u16,
    pub height: u16,
}

#[derive(Debug, Deserialize)]
pub struct SnapshotResult {
    pub snapshot: Snapshot,
}

#[derive(Debug, Deserialize)]
pub struct Snapshot {
    pub panes: Vec<Pane>,
    #[serde(default)]
    pub layouts: Vec<Layout>,
}

/// Decode a reply line into its result, mapping Herdr's error codes.
pub fn result<T: serde::de::DeserializeOwned>(line: &[u8]) -> Result<T, ProviderError> {
    let reply: Reply<T> =
        serde_json::from_slice(line).map_err(|_invalid| ProviderError::Unavailable("bad-reply"))?;
    if let Some(error) = reply.error {
        return Err(match error.code.as_str() {
            "pane_not_found" => ProviderError::Gone("not-found"),
            "invalid_request" => ProviderError::Config("Herdr rejected the request".to_owned()),
            _ => ProviderError::Unavailable("error-reply"),
        });
    }
    reply.result.ok_or(ProviderError::Unavailable("bad-reply"))
}

/// The terminal's size in cells. Herdr reports the rows; the columns are
/// estimated from the pane rectangle less the border the rows show,
/// which can leave one blank column too many.
#[must_use]
pub fn dimensions(pane: &Pane, rect: Option<Rect>) -> (u16, u16) {
    let rows = pane
        .scroll
        .and_then(|scroll| u16::try_from(scroll.viewport_rows).ok())
        .or(rect.map(|rect| rect.height))
        .unwrap_or(24)
        .max(1);
    let columns = rect.map_or(80, |rect| {
        let border = rect.height.saturating_sub(rows);
        rect.width.saturating_sub(border).max(1)
    });
    (columns, rows)
}

/// The rectangle of a pane in a layout.
#[must_use]
pub fn rect_of(layout: &Layout, pane_id: &str) -> Option<Rect> {
    layout
        .panes
        .iter()
        .find(|pane| pane.pane_id == pane_id)
        .map(|pane| pane.rect)
}

/// Decode a visible ANSI read into a grid of the pane's size.
#[must_use]
pub fn screen(read: &Read, columns: u16, rows: u16) -> Screen {
    Screen::decode(&read.text, columns, rows)
}

/// Herdr keeps one agent state per pane: the default record. `unknown`
/// means no report.
#[must_use]
pub fn records(agent: Option<&str>, status: Option<&str>) -> Records {
    let mut records = Records::new();
    if let Some(status) = status.and_then(Status::parse) {
        records.insert(
            None,
            ProgramRecord {
                status,
                app: agent.and_then(bounded_label),
                progress: None,
            },
        );
    }
    records
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/herdr");

    fn fixture(name: &str) -> Vec<u8> {
        std::fs::read(format!("{FIXTURES}/{name}")).expect("fixture")
    }

    fn read(name: &str) -> Read {
        result::<ReadResult>(&fixture(name)).expect("read").read
    }

    #[test]
    fn an_erased_line_disappears_from_the_next_read() {
        let before = screen(&read("pane-read-before-erase.json"), 80, 23);
        let after = screen(&read("pane-read-after-erase.json"), 80, 23);
        assert_eq!(before.row_text(3), "TO BE ERASED");
        assert_eq!(after.row_text(3), "", "the erased row is blank");
        assert_eq!(
            after.row_text(4),
            "counter:    19",
            "rows below keep their place"
        );
        assert_eq!(after.row_text(5), "done, idle");
        assert_eq!(
            before.row_text(5),
            "",
            "nothing carried over from a previous read"
        );
        assert_eq!(after.rows(), 23);
    }

    #[test]
    fn a_full_screen_program_keeps_leading_blank_rows() {
        let screen = screen(&read("pane-read-fullscreen.json"), 80, 23);
        assert_eq!(screen.row_text(0), "");
        assert_eq!(screen.row_text(20), "#!/bin/sh");
        assert_eq!(screen.row_text(22), "demo.sh (END)");
    }

    #[test]
    fn colours_and_serbian_text_survive_a_read() {
        let screen = screen(&read("pane-read-before-erase.json"), 80, 23);
        assert!(screen.row_text(1).contains("Čačak Đurđevdan šž"));
        assert!(screen.row_text(1).contains("Ћирилица Љубав Џеп"));
        assert_eq!(screen.row_text(2), "wide: 中文 ok");
        let red = screen.cell(0, 0).expect("cell").style;
        assert_eq!(red.fg, crate::screen::Color::Indexed(1));
    }

    #[test]
    fn dimensions_come_from_rows_and_the_rectangle() {
        let pane = result::<PaneResult>(&fixture("pane-get.json"))
            .expect("pane")
            .pane;
        let layout = result::<LayoutResult>(&fixture("pane-layout-split.json"))
            .expect("layout")
            .layout;
        assert_eq!(dimensions(&pane, rect_of(&layout, "w1:p1")), (80, 23));
        assert_eq!(dimensions(&pane, None), (80, 23));
    }

    #[test]
    fn status_maps_to_the_default_record_without_titles() {
        let pane = result::<PaneResult>(&fixture("pane-get.json"))
            .expect("pane")
            .pane;
        let records = records(pane.agent.as_deref(), pane.agent_status.as_deref());
        let record = records.get(&None).expect("default record");
        assert_eq!(record.status, Status::Working);
        assert_eq!(record.app.as_deref(), Some("demo"));
        assert!(super::records(Some("demo"), Some("unknown")).is_empty());
    }

    #[test]
    fn unknown_panes_are_gone() {
        let error = result::<ReadResult>(&fixture("pane-not-found.json")).expect_err("error");
        assert_eq!(error, ProviderError::Gone("not-found"));
    }

    #[test]
    fn snapshots_list_panes() {
        let snapshot = result::<SnapshotResult>(&fixture("session-snapshot.json"))
            .expect("snapshot")
            .snapshot;
        let ids: Vec<_> = snapshot
            .panes
            .iter()
            .map(|pane| pane.pane_id.as_str())
            .collect();
        assert_eq!(ids, ["w1:p1", "w1:p2"]);
        assert!(rect_of(&snapshot.layouts[0], "w1:p2").is_some());
    }
}
