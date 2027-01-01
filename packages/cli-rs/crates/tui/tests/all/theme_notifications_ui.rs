//! Mouse/click usability of the custom theme wizard and the notifications panel.

use std::time::Duration;

use opencode_tui::dialogs::{notifications, theme_list};
use opentui::testing::TestApp;
use serde_json::json;

use crate::support::{self, WAIT};

fn at(app: &TestApp, needle: &str) -> (u16, u16) {
    support::at(&app.text(), needle).unwrap_or_else(|| panic!("{needle:?} is not on screen:\n{}", app.text()))
}

fn click(app: &TestApp, needle: &str) {
    let (x, y) = at(app, needle);
    app.click(x, y);
    app.advance(Duration::from_millis(2));
}

#[test]
fn notifications_panel_is_fully_clickable() {
    let app = TestApp::new(100, 32);
    let tui = support::mount_empty(&app, support::component_info(json!({})), None);
    notifications::show(&tui);
    support::wait_for(&app, "Notification mode");
    for label in ["Chat finished", "Question / permission / form", "Error", "Background / subagent", "Sound"] {
        cf(&app, label);
    }

    // Click an event toggle.
    click(&app, "Chat finished");
    assert!(
        app.wait_until(WAIT, || !tui.ro.settings().notifications.event_enabled("chat_done")),
        "the clicked Chat finished toggle did not switch off"
    );
    support::wait_for(&app, "Notification mode");

    // Clicking the mode row opens a clickable picker; click toast.
    click(&app, "Notification mode");
    support::wait_for(&app, "In-app toast");
    click(&app, "In-app toast");
    assert!(
        app.wait_until(WAIT, || tui.ro.settings().notifications.mode(&tui.settings.info()) == "toast"),
        "the clicked mode did not become toast"
    );
    support::wait_for(&app, "Notification mode");

    // Clicking the Test row shows the test toast through the chosen mode.
    click(&app, "Test notification");
    support::wait_for(&app, "Test notification");
}

fn cf(app: &TestApp, label: &str) {
    assert!(app.text().contains(label), "{label:?} missing from the notifications panel:\n{}", app.text());
}

#[test]
fn theme_wizard_is_clickable_from_the_themes_list_to_color_swatches_and_preview() {
    let app = TestApp::new(110, 36);
    let tui = support::mount_empty(&app, support::component_info(json!({})), None);
    theme_list::show(&tui, None);
    support::wait_for(&app, "Create custom theme");
    support::wait_for(&app, "Manage custom themes…");
    support::wait_for(&app, "Import theme…");

    click(&app, "Create custom theme");
    support::wait_for(&app, "Name of the new theme");
    app.press("return");
    support::wait_for(&app, "Semantic tokens");
    for label in ["Name", "Base theme", "Mode", "Background & text", "Preview", "Save", "Cancel", "Duplicate", "Export"] {
        cf(&app, label);
    }

    click(&app, "Background & text");
    support::wait_for(&app, "Base background");
    click(&app, "Base background");
    support::wait_for(&app, "Enter hex…");
    support::wait_for(&app, "Red");
    click(&app, "Red");
    support::wait_for(&app, "Semantic tokens");

    // The footer buttons are always visible and clickable.
    click(&app, "Preview");
    support::wait_for(&app, "Theme preview");
    for label in ["Chat", "Prompt", "Tabs", "Sidebar", "Toast", "Dialog", "Back to editor", "Save and apply", "Cancel"] {
        cf(&app, label);
    }
    click(&app, "Back to editor");
    support::wait_for(&app, "Semantic tokens");
}
