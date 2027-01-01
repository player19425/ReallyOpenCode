//! `/servers`: remote profile hub, switching, clearing, removal and the add wizard.

use crate::support::{self, Fake, Harness, WAIT};

use std::sync::Arc;

use opencode_local::paths::Paths;
use opencode_local::servers::{self, Profile, ProfileKind, Secret, SshConfig};
use opencode_tui::dialogs::server::{self, read_switch_request, take_switch_request};
use opencode_tui::{Args, Deps, Route};
use serde_json::json;

fn fake() -> Fake {
    Fake::new(|seen| match (seen.method.as_str(), seen.path.as_str()) {
        ("GET", "/api/session") => (200, json!({ "data": [], "cursor": {} })),
        _ => support::base(seen, support::DIRECTORY),
    })
}

struct Kit {
    harness: Harness,
    paths: Paths,
    _home: opencode_util::temp::TempDir,
}

impl std::ops::Deref for Kit {
    type Target = Harness;
    fn deref(&self) -> &Harness {
        &self.harness
    }
}

impl Kit {
    fn new() -> Self {
        let home = opencode_util::temp::tempdir().unwrap();
        let paths = support::home_paths(home.path());
        let deps = Deps {
            directory: support::DIRECTORY.into(),
            config: support::config(support::decode(r#"{ "theme": { "name": "opencode", "mode": "dark" } }"#)),
            roots: support::roots(paths.clone(), "test"),
            route: Route::Home,
            ..support::deps(Arc::new(fake()))
        };
        let harness = support::mount_on(support::dark_app(110, 40), deps, Args::default());
        let kit = Self { harness, paths, _home: home };
        kit.wait_for("Model M");
        kit
    }

    fn run(&self, command: &str) {
        self.tui.keymap.dispatch(command, None);
        self.app.advance(std::time::Duration::from_millis(1));
    }
}

fn direct(name: &str, url: &str) -> Profile {
    Profile {
        id: String::new(),
        name: name.into(),
        url: url.into(),
        kind: ProfileKind::Direct,
        ssh: None,
        remote_port: None,
        local_port: None,
        directory: None,
        storage_key: String::new(),
        last_info: None,
    }
}

fn ssh(name: &str) -> Profile {
    Profile {
        id: String::new(),
        name: name.into(),
        url: "http://127.0.0.1:1".into(),
        kind: ProfileKind::Ssh,
        ssh: Some(SshConfig {
            host: "api.example.com".into(),
            user: Some("ubuntu".into()),
            port: Some(2222),
            key: None,
        }),
        remote_port: Some(4096),
        local_port: None,
        directory: Some("/srv/app".into()),
        storage_key: String::new(),
        last_info: None,
    }
}

#[test]
fn server_command_is_discoverable_from_palette_and_slash() {
    let kit = Kit::new();
    let command = kit
        .tui
        .keymap
        .commands()
        .into_iter()
        .find(|command| command.id == "server.manage")
        .expect("server.manage is registered");
    assert_eq!(command.title.as_deref(), Some("Devices & servers"));
    assert_eq!(command.group.as_deref(), Some("System"));
    let slash = command.slash.as_ref().expect("a slash command");
    assert_eq!(slash.name, "servers");
    assert_eq!(slash.aliases, ["remote", "devices", "device"]);
}

#[test]
fn servers_dialog_lists_local_and_saved_profiles_with_status() {
    let kit = Kit::new();
    servers::upsert(&kit.paths, ssh("prod"), Some(Secret::password("pw"))).unwrap();
    servers::upsert(&kit.paths, direct("work", "http://127.0.0.1:1"), None).unwrap();
    servers::set_active(&kit.paths, Some("prod")).unwrap();

    kit.run("server.manage");
    kit.wait_for("This PC (local)");
    kit.wait_for_all(&["prod", "work"]);
    let screen = kit.app.text();
    assert!(screen.contains("SSH tunnel · ubuntu@api.example.com:2222"), "{screen}");
    assert!(screen.contains("/srv/app"), "{screen}");
    assert!(screen.contains("URL · http://127.0.0.1:1"), "{screen}");
    kit.wait_for("Active");
    // The offline probes settle quickly for both profiles (stopped tunnel, refused loopback port).
    kit.wait_for("offline: tunnel stopped");

    // Selecting a profile shows its detail (storage key and URL).
    kit.app.press("down");
    kit.wait_for("Storage key:");
    kit.wait_for("Direct URL");
}

#[test]
fn ssh_device_profile_is_listed_as_a_persistent_ssh_device() {
    let kit = Kit::new();
    servers::upsert(
        &kit.paths,
        Profile {
            id: String::new(),
            name: "vps".into(),
            url: String::new(),
            kind: ProfileKind::SshDevice,
            ssh: Some(SshConfig {
                host: "127.0.0.1".into(),
                user: Some("ubuntu".into()),
                port: Some(1),
                key: None,
            }),
            remote_port: None,
            local_port: None,
            directory: Some("/home/ubuntu".into()),
            storage_key: String::new(),
            last_info: None,
        },
        None,
    )
    .unwrap();
    assert!(!servers::find_name(&kit.paths, "vps").unwrap().unwrap().storage_key.is_empty());
    kit.run("server.manage");
    kit.wait_for("This PC (local)");
    let screen = kit.wait_for("SSH device · nothing to install · ubuntu@127.0.0.1:1");
    assert!(screen.contains("vps"), "{screen}");
}

#[test]
fn switching_to_a_profile_persists_active_and_requests_relaunch() {
    let kit = Kit::new();
    servers::upsert(&kit.paths, direct("work", "http://127.0.0.1:1"), None).unwrap();
    kit.run("server.manage");
    kit.wait_for("This PC (local)");
    kit.wait_for("work");
    kit.app.press("down");
    kit.app.press("return");
    let quit = kit.app.wait_until(WAIT, || kit.app.is_quitting());
    assert!(quit, "{}", kit.app.text());

    assert_eq!(servers::active(&kit.paths).unwrap().unwrap().name, "work");
    let request = take_switch_request(&kit.paths).expect("a switch request");
    assert_eq!(request.profile.as_deref(), Some("work"));
    assert_eq!(read_switch_request(&kit.paths).unwrap(), None);
}

#[test]
fn switching_to_local_clears_the_active_profile_and_requests_local() {
    let kit = Kit::new();
    servers::upsert(&kit.paths, direct("work", "http://127.0.0.1:1"), None).unwrap();
    servers::set_active(&kit.paths, Some("work")).unwrap();
    kit.run("server.manage");
    kit.wait_for("This PC (local)");
    kit.wait_for("work");
    // The active profile is focused initially; jump to the local row.
    kit.app.press("home");
    kit.app.press("return");
    let quit = kit.app.wait_until(WAIT, || kit.app.is_quitting());
    assert!(quit, "{}", kit.app.text());
    assert_eq!(servers::active(&kit.paths).unwrap(), None);
    let request = take_switch_request(&kit.paths).expect("a switch request");
    assert_eq!(request.profile, None);
    let error = std::fs::read_to_string(server::switch_file(&kit.paths)).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
}

#[test]
fn remove_requires_a_second_press_and_deletes_the_profile() {
    let kit = Kit::new();
    servers::upsert(&kit.paths, direct("work", "http://127.0.0.1:1"), None).unwrap();
    kit.run("server.manage");
    kit.wait_for("This PC (local)");
    kit.wait_for("work");
    kit.app.press("down");
    kit.app.press("d");
    kit.wait_for("Press d again to remove work");
    assert_eq!(servers::list(&kit.paths).unwrap().len(), 1);
    kit.app.press("d");
    let removed = kit.app.wait_until(WAIT, || servers::list(&kit.paths).unwrap().is_empty());
    assert!(removed, "{}", kit.app.text());
    kit.wait_for("Removed server profile \"work\"");
    kit.wait_for("This PC (local)");
}

#[test]
fn sync_config_rejects_local_and_direct_profiles_with_a_clear_message() {
    let kit = Kit::new();
    servers::upsert(&kit.paths, direct("work", "http://127.0.0.1:1"), None).unwrap();
    kit.run("server.manage");
    kit.wait_for("This PC (local)");
    kit.wait_for("work");
    kit.app.press("down");
    kit.app.press("s");
    kit.wait_for("requires an SSH profile");
    assert!(kit.tui.dialogs.is_open());
    assert!(!server::switch_file(&kit.paths).exists());
}

#[test]
fn add_wizard_opens_and_masks_password_input() {
    let kit = Kit::new();
    kit.run("server.manage");
    kit.wait_for("This PC (local)");
    kit.app.press("a");
    kit.wait_for("Add device");
    kit.wait_for("SSH device (nothing to install)");
    kit.wait_for("URL + password/token");
    kit.wait_for("Pairing link or code");
    kit.app.press("down");
    kit.app.press("down");
    kit.app.press("return");
    kit.wait_for("Profile name");
    kit.app.type_text("staging");
    kit.app.press("return");
    kit.wait_for("Server URL");
    kit.app.type_text("https://staging.example.com");
    kit.app.press("return");
    kit.wait_for("Password or token");
    kit.app.type_text("super-secret-token");
    kit.app.advance(std::time::Duration::from_millis(1));
    let screen = kit.app.text();
    assert!(!screen.contains("super-secret-token"), "{screen}");
    assert!(screen.contains('•'), "{screen}");
    // Escape returns to the hub without spawning a subprocess.
    kit.app.press("escape");
    kit.wait_for("This PC (local)");
    assert!(servers::list(&kit.paths).unwrap().is_empty());
}

#[test]
fn pair_action_opens_the_pairing_wizard() {
    let kit = Kit::new();
    kit.run("server.manage");
    kit.wait_for("This PC (local)");
    kit.app.press("p");
    kit.wait_for("Pairing link or code");
    kit.app.type_text("ABC123");
    kit.app.press("return");
    kit.wait_for("Profile name");
    assert!(kit.app.text().contains("Pairing"), "{}", kit.app.text());
}
