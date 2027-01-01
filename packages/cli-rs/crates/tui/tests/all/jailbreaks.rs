//! `/jailbreaks`: cached GitHub prompt library loaded into the composer without submitting.

use crate::support::{self, wait_for};

use opentui::testing::TestApp;
use serde_json::json;

fn path_hash(path: &str) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in path.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

#[test]
fn cached_prompt_is_put_in_the_composer_without_submitting() {
    let dir = opencode_util::temp::tempdir().unwrap();
    let paths = support::paths(dir.path());
    let root = paths.cache.join("jailbreaks");
    let prompts = root.join("prompts");
    std::fs::create_dir_all(&prompts).unwrap();
    let path = "Demo/Hello.md";
    std::fs::write(prompts.join(format!("{}.md", path_hash(path))), "JAILBREAK PROMPT TEXT\nsecond line").unwrap();
    std::fs::write(
        root.join("index.json"),
        json!({
            "fetched_at": 1,
            "source": "https://github.com/togg53192-cmd/jailbreaks",
            "prompts": [{
                "category": "Demo provider",
                "model": "Demo",
                "title": "Demo — Hello.md",
                "file": "Hello.md",
                "path": path,
                "description": "A demo prompt"
            }]
        })
        .to_string(),
    )
    .unwrap();

    let app = TestApp::new(110, 36);
    let tui = support::mount_empty(&app, support::component_info(json!({})), support::roots(paths, "latest"));
    tui.keymap.dispatch("ro.jailbreaks", None);
    wait_for(&app, "Jailbreaks prompt library");
    let screen = app.text();
    assert!(screen.contains("Demo — Hello.md"), "{screen}");
    assert!(screen.contains("Update list from GitHub"), "{screen}");
    // The first row is the update action; the second is the cached prompt.
    app.press("down");
    app.press("return");
    assert!(
        app.wait_until(std::time::Duration::from_secs(2), || {
            tui.textarea.borrow().as_ref().is_some_and(|field| field.text() == "JAILBREAK PROMPT TEXT\nsecond line")
        }),
        "prompt was not placed in the composer:\n{}",
        app.text()
    );
    // Loading it must not submit/send it: the composer still holds the text and the dialog is closed.
    let screen = app.text();
    assert!(screen.contains("JAILBREAK PROMPT TEXT"), "{screen}");
    assert!(!screen.contains("Jailbreaks prompt library"), "{screen}");
}
