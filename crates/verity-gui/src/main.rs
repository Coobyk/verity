#![forbid(unsafe_code)]
// GUI app: no console window next to the window on Windows. Headless
// `--snap`/`--tree` write files, so losing stdout there is fine.
#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod theme;
mod ui;
mod worker;

use std::time::Duration;

use rune::{App, AppSpec};
use ui::State;
use verity_core::mtproto::{FmtKind, FmtSpan, ReactionInfo, TopicMessage};
use worker::{DmRow, HarnessInfo, LoginStep, Sel};

fn app_spec() -> AppSpec<State> {
    AppSpec {
        scenes: &[
            ("onboarding", scene_onboarding),
            ("wizard_harness", scene_wizard_harness),
            ("wizard_source", scene_wizard_source),
            ("wizard_details", scene_wizard_details),
            ("chat", scene_chat),
            ("chat_attach", scene_chat_attach),
        ],
        setup: Some(ui::setup_runtime),
        poll: Some(ui::poll),
        on_key: Some(ui::on_key),
        ..AppSpec::new("Verity", (1040.0, 680.0), State::default, ui::view)
    }
}

fn main() {
    // Window, taskbar and Alt+Tab icon — before the first window opens.
    let _ = rune::set_app_icon(include_bytes!("../assets/icon.png").to_vec());
    let app = App::new(app_spec())
        .init(State::default)
        .settle_ready(Duration::from_secs(2), |s: &State| s.ready_for_capture());
    if !rune::is_headless() {
        let handle = app.handle();
        let worker_handle = handle.clone();
        let commands = worker::spawn_worker(std::sync::Arc::new(move |ev| {
            worker_handle.update(move |s, _| ui::apply_event(s, ev));
        }));
        handle.update(move |s, _| {
            s.worker = Some(commands);
        });
    }
    app.run();
}

fn scene_onboarding(s: &mut State) {
    s.login_step = Some(LoginStep::Phone);
}

fn harness(
    id: &str,
    label: &str,
    bin: &str,
    installed: bool,
    installable: bool,
    note: &str,
) -> HarnessInfo {
    HarnessInfo {
        id: id.into(),
        label: label.into(),
        bin: bin.into(),
        installed,
        installable,
        note: note.into(),
    }
}

fn sample_harnesses() -> Vec<HarnessInfo> {
    vec![
        harness(
            "agentastic",
            "agentastic — Agentastic Code Free High over ACP",
            "agentastic",
            true,
            false,
            "installed",
        ),
        harness(
            "devin",
            "devin — Devin over ACP",
            "devin",
            true,
            true,
            "installed",
        ),
        harness(
            "pi",
            "pi — pi agent CLI",
            "pi",
            false,
            true,
            "cargo install pi-rs",
        ),
        harness(
            "echo",
            "echo — test harness",
            "echo",
            true,
            false,
            "built in",
        ),
        harness(
            "claude-code-acp",
            "claude-code-acp — Claude over ACP",
            "claude-code-acp",
            false,
            true,
            "npm install -g @zed-industries/claude-code-acp",
        ),
        harness(
            "codex",
            "codex acp — Codex over ACP",
            "codex",
            false,
            true,
            "npm install -g @openai/codex",
        ),
    ]
}

fn wizard_base(s: &mut State) {
    s.logged_in = true;
    s.snapshot_received = true;
    s.setup.open = true;
    s.setup.harnesses = sample_harnesses();
}

fn scene_wizard_harness(s: &mut State) {
    wizard_base(s);
    s.setup.step = ui::WizardStep::Harness;
    s.setup.harness = "agentastic".into();
}

fn scene_wizard_source(s: &mut State) {
    wizard_base(s);
    s.setup.step = ui::WizardStep::Source;
}

fn scene_wizard_details(s: &mut State) {
    wizard_base(s);
    s.setup.step = ui::WizardStep::Details;
    s.setup.create_mode = true;
    s.setup.name.text = "Rey".into();
    s.setup.username.text = "rey_bot".into();
}

fn dm(user_id: i64, label: &str, available: bool) -> DmRow {
    DmRow {
        user_id,
        label: label.into(),
        available,
    }
}

fn span(text: &str, needle: &str, kind: FmtKind) -> FmtSpan {
    let start = text.find(needle).expect("sample formatting needle exists");
    FmtSpan {
        kind,
        start,
        len: needle.len(),
        url: None,
        lang: None,
    }
}

fn link_span(text: &str, needle: &str, url: &str) -> FmtSpan {
    let mut span = span(text, needle, FmtKind::Link);
    span.url = Some(url.into());
    span
}

fn sample_incoming() -> TopicMessage {
    let text = "morning briefing:\n✓ Calendar → 2pm double-booking resolved · board review kept\n✓ Deck → numbers checked against finance sheet · 2 stale slides flagged\n✓ Offsite → 3 venues shortlisted · dates held on each\n\ntwo things need you today: the deck review at 2pm and a yes/no on the marina. smoke checks are done, cargo test -p verity-gui is green, release notes are linked, and the spoiler hidden token path is redacted.".to_string();
    let spans = vec![
        span(&text, "morning briefing:", FmtKind::Bold),
        span(&text, "smoke checks", FmtKind::Italic),
        span(&text, "cargo test -p verity-gui", FmtKind::Code),
        link_span(&text, "release notes", "https://core.telegram.org/bots/api"),
        span(&text, "hidden token path", FmtKind::Spoiler),
    ];
    TopicMessage {
        id: 1,
        date: 1_767_000_000,
        sender: "@rey_bot".into(),
        sender_id: Some(1001),
        text,
        spans,
        reactions: vec![ReactionInfo {
            emoji: "👍".into(),
            count: 2,
            chosen: true,
        }],
    }
}

fn sample_outgoing() -> TopicMessage {
    let text = "Board math is ready: budget variance uses 15% × 24000, release notes stay linked, and the estimate is\n\n$$\\frac{15}{100}\\times 24000 = 3600$$".to_string();
    let spans = vec![
        span(&text, "budget variance", FmtKind::Bold),
        span(&text, "15% × 24000", FmtKind::Code),
        link_span(&text, "release notes", "https://core.telegram.org/bots/api"),
    ];
    TopicMessage {
        id: 2,
        date: 1_767_000_120,
        sender: "me".into(),
        sender_id: Some(42),
        text,
        spans,
        reactions: Vec::new(),
    }
}

fn sample_venue_incoming() -> TopicMessage {
    TopicMessage {
        id: 3,
        date: 1_767_000_240,
        sender: "@rey_bot".into(),
        sender_id: Some(1001),
        text: "the marina house is the pick: seats all 40, the mid-week rate came in 15% under budget, and they'll hold the date until tomorrow.".into(),
        spans: Vec::new(),
        reactions: Vec::new(),
    }
}

fn sample_quick_outgoing() -> TopicMessage {
    TopicMessage {
        id: 4,
        date: 1_767_000_360,
        sender: "me".into(),
        sender_id: Some(42),
        text: "take the venue — i'll do the deck".into(),
        spans: Vec::new(),
        reactions: vec![ReactionInfo {
            emoji: "🔥".into(),
            count: 1,
            chosen: false,
        }],
    }
}

fn scene_chat(s: &mut State) {
    s.logged_in = true;
    s.snapshot_received = true;
    s.setup.skipped = true;
    s.dms = vec![
        dm(1001, "@rey_bot", true),
        dm(1002, "@scout_bot", true),
        dm(1003, "@inbox_bot", true),
        dm(1004, "@ledger_bot", true),
        dm(1005, "@offsite_crew", false),
    ];
    s.selected = Some(Sel::Dm(1001));
    s.me = Some(42);
    s.messages = vec![
        sample_incoming(),
        sample_outgoing(),
        sample_venue_incoming(),
        sample_quick_outgoing(),
    ];
    s.sync_math = true;
}

fn scene_chat_attach(s: &mut State) {
    scene_chat(s);
    s.pending_files = vec![
        std::path::PathBuf::from("C:/fixture/venue-map.pdf"),
        std::path::PathBuf::from("C:/fixture/floorplan-final.png"),
    ];
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Env, Key, KeyEvent, Mods, Runtime};

    fn runtime_with(scene: fn(&mut State)) -> Runtime<State> {
        let app = App::new(app_spec()).init(move || {
            let mut state = State::default();
            scene(&mut state);
            state
        });
        let mut rt = app.headless_runtime((1040.0, 680.0), Env::new(false, 1.0));
        rt.frame(0.0);
        rt
    }

    fn click(rt: &mut Runtime<State>, key: &str) {
        let (x, y) = rt
            .find(key)
            .unwrap_or_else(|| panic!("missing element {key}"));
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.0);
    }

    #[test]
    fn wizard_navigates_validates_and_goes_back() {
        let mut rt = runtime_with(scene_wizard_harness);
        assert_eq!(rt.state.setup.step, ui::WizardStep::Harness);

        click(&mut rt, "wizard-continue");
        assert_eq!(rt.state.setup.step, ui::WizardStep::Source);

        click(&mut rt, "source-create");
        assert_eq!(rt.state.setup.step, ui::WizardStep::Details);

        click(&mut rt, "wizard-optional-toggle");
        assert!(rt.state.setup.optional_open);

        rt.state.setup.name.text.clear();
        click(&mut rt, "wizard-submit");
        assert!(rt.state.setup.error.contains("Bot name"));
        assert!(rt.presented("wizard-error").is_some());

        click(&mut rt, "wizard-back");
        assert_eq!(rt.state.setup.step, ui::WizardStep::Source);
    }

    #[test]
    fn sidebar_search_filters_dms() {
        let mut rt = runtime_with(scene_chat);
        rt.update(|s, _| {
            s.search.text = "scout".into();
            s.search.sync_invariants();
        });
        rt.frame(0.0);
        assert!(rt.presented("dm-1002").is_some());
        assert!(rt.presented("dm-1001").is_none());

        rt.update(|s, _| {
            s.search.text.clear();
            s.search.sync_invariants();
        });
        rt.frame(0.0);
        assert!(rt.presented("dm-1001").is_some());
    }

    #[test]
    fn chat_switches_reveals_spoiler_and_sends_composer() {
        let mut rt = runtime_with(scene_chat);
        assert_eq!(rt.state.selected, Some(Sel::Dm(1001)));

        click(&mut rt, "dm-1002");
        assert_eq!(rt.state.selected, Some(Sel::Dm(1002)));
        assert!(rt.state.sent_commands.contains(&"select"));

        rt.update(|s, _| s.messages = vec![sample_incoming()]);
        rt.frame(0.0);
        let incoming = sample_incoming();
        let start = incoming.text.find("hidden token path").unwrap();
        click(&mut rt, &format!("spoiler:1:{start}"));
        assert!(rt.state.revealed_spoilers.contains(&(1, start)));

        click(&mut rt, "composer");
        rt.key(KeyEvent {
            key: Key::Text("hello scout".into()),
            mods: Mods::default(),
        });
        rt.key(KeyEvent {
            key: Key::Enter,
            mods: Mods::default(),
        });
        rt.frame(0.0);
        assert!(rt.state.sent_commands.contains(&"send"));
        assert!(rt.state.composer.text.is_empty());
    }

    #[test]
    fn composer_plus_attaches_files_and_send_uploads_them() {
        let mut rt = runtime_with(scene_chat);
        click(&mut rt, "composer-plus");
        rt.frame(0.0);
        rt.resolve_file_dialog_files(Some(vec![
            std::path::PathBuf::from("C:/fixture/venue.pdf"),
            std::path::PathBuf::from("C:/fixture/floorplan.png"),
        ]))
        .expect("file dialog answers");
        rt.frame(0.0);
        assert_eq!(rt.state.pending_files.len(), 2);
        assert!(rt.presented("attach-0").is_some());

        click(&mut rt, "attach-remove-0");
        assert_eq!(rt.state.pending_files.len(), 1);

        click(&mut rt, "composer");
        rt.key(KeyEvent {
            key: Key::Text("floor plan".into()),
            mods: Mods::default(),
        });
        rt.key(KeyEvent {
            key: Key::Enter,
            mods: Mods::default(),
        });
        rt.frame(0.0);
        assert!(rt.state.sent_commands.contains(&"send-files"));
        assert!(rt.state.pending_files.is_empty());
        assert!(rt.state.composer.text.is_empty());
    }
}
