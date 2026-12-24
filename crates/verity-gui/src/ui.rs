//! State and views for the Rune Verity shell.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use rune::{
    auto_grow, col, el, rich, row, text, text_input, Cursor, Cx, El, Image, ImageCache, Key,
    KeyEvent, Link, ScrollSpec, Span, TextEdit, Tx, Waker,
};
use tokio::sync::mpsc;
use verity_core::mtproto::{split_math, Blk, FmtKind, FmtSpan, TopicMessage};

use crate::theme;
use crate::worker::{self, Cmd, DmRow, Ev, HarnessInfo, LoginStep, Sel};

macro_rules! c {
    ($color:expr) => {
        *$color
    };
}

const HARNESS_IDS: [&str; 7] = ["agentastic", "devin", "pi", "echo", "claude-code-acp", "codex", "custom"];

#[derive(Clone)]
enum MathEntry {
    Loading,
    Ready {
        image: Image,
        width: u32,
        height: u32,
        seen_in_view: bool,
    },
    Failed {
        seen_in_view: bool,
    },
}

#[derive(Clone)]
enum MathVisual {
    Loading,
    Ready {
        image: Image,
        width: u32,
        height: u32,
    },
    Failed,
}

struct MathShared {
    entries: HashMap<(String, bool, bool), MathEntry>,
    cache: Option<Arc<ImageCache>>,
    waker: Option<Waker>,
}

/// Formula PNGs compile off the UI thread. The store is interior-mutable
/// because Rune views are immutable; `generation` tells `poll` when a
/// background formula became drawable.
pub struct MathStore {
    shared: Arc<Mutex<MathShared>>,
    generation: Arc<AtomicUsize>,
}

impl Default for MathStore {
    fn default() -> Self {
        Self {
            shared: Arc::new(Mutex::new(MathShared {
                entries: HashMap::new(),
                cache: None,
                waker: None,
            })),
            generation: Arc::new(AtomicUsize::new(0)),
        }
    }
}

impl MathStore {
    fn configure(&self, cache: Arc<ImageCache>, waker: Waker) {
        let mut shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        shared.cache = Some(cache);
        shared.waker = Some(waker);
    }

    fn generation(&self) -> usize {
        self.generation.load(Ordering::Relaxed)
    }

    fn bump(shared: &Arc<Mutex<MathShared>>, generation: &Arc<AtomicUsize>) {
        generation.fetch_add(1, Ordering::Relaxed);
        let waker = shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .waker
            .clone();
        if let Some(waker) = waker {
            waker();
        }
    }

    fn render_one(
        cache: &ImageCache,
        tex: &str,
        display: bool,
        dark: bool,
    ) -> Result<(Image, u32, u32), String> {
        let png = verity_math::render_latex(tex, display, 2.0, dark)?;
        let (width, height) = worker::png_dimensions(&png).ok_or("invalid PNG header")?;
        let image = cache.load(Arc::<[u8]>::from(png));
        image.wait().map_err(|e| e.0.clone())?;
        Ok((image, width, height))
    }

    /// Synchronous rendering used only by deterministic headless scenes.
    fn render_sync(&self, tex: &str, display: bool, dark: bool) {
        let key = (tex.to_string(), display, dark);
        let cache = {
            let shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            if shared.entries.contains_key(&key) {
                return;
            }
            shared.cache.clone()
        };
        let entry = match cache {
            Some(cache) => match Self::render_one(&cache, tex, display, dark) {
                Ok((image, width, height)) => MathEntry::Ready {
                    image,
                    width,
                    height,
                    seen_in_view: false,
                },
                Err(_) => MathEntry::Failed {
                    seen_in_view: false,
                },
            },
            None => MathEntry::Failed {
                seen_in_view: false,
            },
        };
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .insert(key, entry);
        self.generation.fetch_add(1, Ordering::Relaxed);
    }

    fn settled(&self) -> bool {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .values()
            .all(|entry| match entry {
                MathEntry::Loading => false,
                MathEntry::Ready { seen_in_view, .. } | MathEntry::Failed { seen_in_view } => {
                    *seen_in_view
                }
            })
    }

    fn ensure(&self, tex: &str, display: bool, dark: bool) -> MathVisual {
        let key = (tex.to_string(), display, dark);
        let mut shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = shared.entries.get_mut(&key) {
            return match entry {
                MathEntry::Loading => MathVisual::Loading,
                MathEntry::Ready {
                    image,
                    width,
                    height,
                    seen_in_view,
                } => {
                    *seen_in_view = true;
                    MathVisual::Ready {
                        image: image.clone(),
                        width: *width,
                        height: *height,
                    }
                }
                MathEntry::Failed { seen_in_view } => {
                    *seen_in_view = true;
                    MathVisual::Failed
                }
            };
        }
        shared.entries.insert(key.clone(), MathEntry::Loading);
        let (cache, generation, shared_arc) = (
            shared.cache.clone(),
            self.generation.clone(),
            self.shared.clone(),
        );
        drop(shared);

        let Some(cache) = cache else {
            shared_arc
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .entries
                .insert(key, MathEntry::Failed { seen_in_view: true });
            return MathVisual::Failed;
        };
        let tex_owned = tex.to_string();
        std::thread::spawn(move || {
            let entry = match MathStore::render_one(&cache, &tex_owned, display, dark) {
                Ok((image, width, height)) => MathEntry::Ready {
                    image,
                    width,
                    height,
                    seen_in_view: false,
                },
                Err(_) => MathEntry::Failed {
                    seen_in_view: false,
                },
            };
            shared_arc
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .entries
                .insert((tex_owned, display, dark), entry);
            MathStore::bump(&shared_arc, &generation);
        });
        MathVisual::Loading
    }
}

struct AvatarImage {
    image: Image,
    ready_in_view: bool,
}

#[derive(Default)]
struct AvatarStore {
    images: RefCell<HashMap<(String, u32), AvatarImage>>,
    visible: RefCell<HashSet<(String, u32)>>,
}

impl AvatarStore {
    fn begin_view(&self) {
        self.visible.borrow_mut().clear();
    }

    fn image(&self, cache: &ImageCache, label: &str, size: f32) -> Option<Image> {
        let name = label.trim_start_matches('@');
        if name.is_empty() {
            return None;
        }
        let key = (name.to_string(), size.to_bits());
        self.visible.borrow_mut().insert(key.clone());
        if let Some(entry) = self.images.borrow_mut().get_mut(&key) {
            if entry.image.is_ready() {
                entry.ready_in_view = true;
            }
            return Some(entry.image.clone());
        }
        let seed = verity_core::pfp::name_seed(name);
        let svg = verity_core::pfp::render_svg(seed, 128, None, true);
        let svg = String::from_utf8(svg)
            .ok()?
            .replacen("<rect width='128' height='128' fill='#101014'/>", "", 1)
            .into_bytes();
        if svg.is_empty() {
            return None;
        }
        let image = cache.svg(Arc::<[u8]>::from(svg), size, 2.0);
        let mut images = self.images.borrow_mut();
        if images.len() >= 128 {
            images.clear();
        }
        images.insert(
            key,
            AvatarImage {
                ready_in_view: image.is_ready(),
                image: image.clone(),
            },
        );
        Some(image)
    }

    fn decoded(&self) -> bool {
        let visible = self.visible.borrow();
        self.images
            .borrow()
            .iter()
            .filter(|(key, _)| visible.contains(key))
            .all(|(_, entry)| entry.image.is_ready())
    }

    fn ready(&self) -> bool {
        let visible = self.visible.borrow();
        self.images
            .borrow()
            .iter()
            .filter(|(key, _)| visible.contains(key))
            .all(|(_, entry)| entry.image.is_ready() && entry.ready_in_view)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WizardStep {
    Harness,
    Source,
    Details,
}

pub struct SetupState {
    pub open: bool,
    pub skipped: bool,
    pub step: WizardStep,
    pub harness: String,
    pub harnesses: Vec<HarnessInfo>,
    pub installing: Option<String>,
    pub pi_bin: TextEdit,
    pub custom_acp: TextEdit,
    pub create_mode: bool,
    pub name: TextEdit,
    pub username: TextEdit,
    pub token: TextEdit,
    pub instructions: TextEdit,
    pub model: TextEdit,
    pub greeting: TextEdit,
    pub optional_open: bool,
    pub error: String,
    pub busy: bool,
}

impl Default for SetupState {
    fn default() -> Self {
        Self {
            open: false,
            skipped: false,
            step: WizardStep::Harness,
            harness: "agentastic".into(),
            harnesses: Vec::new(),
            installing: None,
            pi_bin: TextEdit::new("pi"),
            custom_acp: TextEdit::default(),
            create_mode: true,
            name: TextEdit::default(),
            username: TextEdit::default(),
            token: TextEdit::default().secure(),
            instructions: TextEdit::default(),
            model: TextEdit::default(),
            greeting: TextEdit::default(),
            optional_open: false,
            error: String::new(),
            busy: false,
        }
    }
}

pub struct SettingsState {
    pub open: bool,
    /// One field per `verity_core::config::SETTINGS` entry, same order.
    pub fields: Vec<TextEdit>,
    pub status: String,
}

impl Default for SettingsState {
    fn default() -> Self {
        Self {
            open: false,
            fields: (0..verity_core::config::SETTINGS.len())
                .map(|_| TextEdit::default())
                .collect(),
            status: String::new(),
        }
    }
}

pub struct State {
    pub settings: SettingsState,
    pub worker: Option<mpsc::UnboundedSender<Cmd>>,
    pub dms: Vec<DmRow>,
    pub selected: Option<Sel>,
    pub messages: Vec<TopicMessage>,
    pub me: Option<i64>,
    pub login_step: Option<LoginStep>,
    pub logged_in: bool,
    pub snapshot_received: bool,
    pub status: String,
    pub composer: TextEdit,
    pub pending_files: Vec<std::path::PathBuf>,
    pub search: TextEdit,
    pub login_api_id: TextEdit,
    pub login_api_hash: TextEdit,
    pub login_phone: TextEdit,
    pub login_code: TextEdit,
    pub login_password: TextEdit,
    pub setup: SetupState,
    pub revealed_spoilers: HashSet<(i32, usize)>,
    pub image_cache: Option<Arc<ImageCache>>,
    avatars: AvatarStore,
    pub math: MathStore,
    pub math_seen: usize,
    pub sync_math: bool,
    pub sent_commands: Vec<&'static str>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            settings: SettingsState::default(),
            worker: None,
            dms: Vec::new(),
            selected: None,
            messages: Vec::new(),
            me: None,
            login_step: None,
            logged_in: false,
            snapshot_received: false,
            status: String::new(),
            composer: TextEdit::default(),
            pending_files: Vec::new(),
            search: TextEdit::default(),
            login_api_id: TextEdit::default(),
            login_api_hash: TextEdit::default().secure(),
            login_phone: TextEdit::default(),
            login_code: TextEdit::default(),
            login_password: TextEdit::default().secure(),
            setup: SetupState::default(),
            revealed_spoilers: HashSet::new(),
            image_cache: None,
            avatars: AvatarStore::default(),
            math: MathStore::default(),
            math_seen: 0,
            sync_math: false,
            sent_commands: Vec::new(),
        }
    }
}

impl State {
    pub fn ready_for_capture(&self) -> bool {
        self.avatars.ready() && self.math.settled()
    }
}

/// Populate the settings fields from disk when the screen opens — edits
/// always start from what's actually configured.
fn open_settings(s: &mut State) {
    use verity_core::config::{Config, SETTINGS};
    let cfg = Config::load().unwrap_or_default();
    for (i, spec) in SETTINGS.iter().enumerate() {
        let value = cfg.get(spec.key).unwrap_or_default();
        s.settings.fields[i] = if spec.secret && !value.is_empty() {
            TextEdit::new(&value).secure()
        } else {
            TextEdit::new(&value)
        };
    }
    s.settings.status.clear();
    s.settings.open = true;
}

fn save_settings(s: &mut State) {
    use verity_core::config::{Config, SETTINGS};
    match Config::load() {
        Ok(mut cfg) => {
            let mut bad = None;
            for (i, spec) in SETTINGS.iter().enumerate() {
                let value = s.settings.fields[i].text.trim();
                let value = (!value.is_empty()).then(|| value.to_string());
                if let Err(e) = cfg.set(spec.key, value) {
                    bad = Some(format!("{}: {e}", spec.key));
                    break;
                }
            }
            if let Some(e) = bad {
                s.settings.status = e;
            } else {
                match cfg.save() {
                    Ok(()) => {
                        s.settings.status = "saved — restart serve for changes to take effect".into();
                    }
                    Err(e) => s.settings.status = format!("save failed: {e}"),
                }
            }
        }
        Err(e) => s.settings.status = format!("config: {e}"),
    }
}

fn settings_view(s: &State) -> El {
    use verity_core::config::SETTINGS;
    let mut card = col()
        .key("settings-card")
        .w(560.0)
        .padding(24.0)
        .gap(10.0)
        .radius(18.0)
        .continuous_corners()
        .fill(c!(theme::BG_PANEL))
        .border(1.0, c!(theme::HAIRLINE))
        .child(title("Settings", theme::TITLE))
        .child(muted(
            "Same values as `verity settings` and the /set bot command — blank means default.",
        ));

    for (i, spec) in SETTINGS.iter().enumerate() {
        let hint = if spec.default.is_empty() {
            spec.label.to_string()
        } else {
            format!("{} — default: {}", spec.label, spec.default)
        };
        let mut input = text_input(&s.settings.fields[i], theme::BODY)
            .key(spec.key)
            .single_line()
            .label(spec.label)
            .placeholder(hint, c!(theme::TEXT_MUTED));
        input = input.on_edit(move |s: &mut State| &mut s.settings.fields[i]);
        if spec.secret {
            input = input.secure();
        }
        card = card.child(input_shell(input));
    }

    if !s.settings.status.is_empty() {
        card = card.child(
            text(s.settings.status.clone())
                .font(theme::LABEL)
                .color(c!(theme::TEXT_MUTED))
                .wrap(),
        );
    }
    card = card.child(
        row()
            .gap(12.0)
            .center_y()
            .child(primary_button("settings-save", "Save", false, |s| {
                save_settings(s);
            }))
            .child(subtle_button("settings-close", "close", |s| {
                s.settings.open = false;
            })),
    );

    col()
        .w_full()
        .h_full()
        .center()
        .fill(c!(theme::BG_CANVAS))
        .child(card)
}

fn command_name(cmd: &Cmd) -> &'static str {
    match cmd {
        Cmd::Configure { .. } => "configure",
        Cmd::LoginPhone(_) => "login-phone",
        Cmd::LoginCode(_) => "login-code",
        Cmd::LoginPassword(_) => "login-password",
        Cmd::Refresh => "refresh",
        Cmd::Select(_) => "select",
        Cmd::Send(_) => "send",
        Cmd::SendFiles { .. } => "send-files",
        Cmd::React { .. } => "react",
        Cmd::CreateBot { .. } => "create-bot",
        Cmd::RegisterBot { .. } => "register-bot",
        Cmd::SetPiBin(_) => "set-pi-bin",
        Cmd::DetectHarnesses => "detect-harnesses",
        Cmd::InstallHarness(_) => "install-harness",
    }
}

pub fn send_cmd(s: &mut State, cmd: Cmd) {
    s.sent_commands.push(command_name(&cmd));
    if let Some(worker) = &s.worker {
        let _ = worker.send(cmd);
    }
}

pub fn apply_event(s: &mut State, ev: Ev) {
    match ev {
        Ev::Snapshot {
            dms,
            selected,
            messages,
            me,
        } => {
            s.dms = dms;
            s.selected = selected;
            s.messages = messages;
            s.me = me;
            s.snapshot_received = true;
        }
        Ev::Messages { sel, messages } => {
            if s.selected == Some(sel) {
                s.messages = messages;
            }
        }
        Ev::Status(status) => s.status = status,
        Ev::NeedApiKeys => {
            s.logged_in = false;
            s.login_step = Some(LoginStep::ApiId);
        }
        Ev::NeedPhone => {
            s.logged_in = false;
            s.login_step = Some(LoginStep::Phone);
        }
        Ev::NeedCode { delivery, resend } => {
            s.login_step = Some(LoginStep::Code { delivery, resend });
        }
        Ev::NeedPassword => s.login_step = Some(LoginStep::Password),
        Ev::LoggedIn => {
            s.logged_in = true;
            s.login_step = None;
        }
        Ev::BotReady { name, username } => {
            s.setup.busy = false;
            s.setup.error.clear();
            s.setup.open = false;
            s.setup.skipped = true;
            s.status = match username {
                Some(username) => format!("{name} ready as @{username}"),
                None => format!("{name} ready"),
            };
        }
        Ev::BotSetupFailed => {
            s.setup.busy = false;
            if s.setup.error.is_empty() {
                s.setup.error = "Bot setup failed — check the status line and try again.".into();
            }
        }
        Ev::Harnesses(harnesses) => {
            s.setup.harnesses = harnesses;
            s.setup.installing = None;
        }
    }
}

pub fn setup_runtime(s: &mut State, waker: Waker) {
    let cache = Arc::new(ImageCache::new(waker.clone()));
    s.image_cache = Some(cache.clone());
    s.math.configure(cache, waker);
    if s.sync_math {
        let mut maths = Vec::new();
        for msg in &s.messages {
            let dark = msg.sender_id != s.me;
            for block in split_math(msg) {
                if let Blk::Math { tex, display } = block {
                    maths.push((tex, display, dark));
                }
            }
        }
        for (tex, display, dark) in maths {
            s.math.render_sync(&tex, display, dark);
        }
        s.math_seen = s.math.generation();
    }
}

pub fn poll(s: &mut State, _: f64, _: &mut Tx) -> bool {
    let generation = s.math.generation();
    let math_changed = if generation != s.math_seen {
        s.math_seen = generation;
        true
    } else {
        false
    };
    let avatars_changed = s.avatars.decoded() && !s.avatars.ready();
    math_changed || avatars_changed
}

pub fn wizard_visible(s: &State) -> bool {
    s.setup.open || (s.logged_in && s.snapshot_received && s.dms.is_empty() && !s.setup.skipped)
}

pub fn view(s: &State, cx: &mut Cx<State>) -> El {
    cx.foreground(c!(theme::TEXT_PRIMARY));
    s.avatars.begin_view();
    if s.login_step.is_some() {
        onboarding_view(s)
    } else if wizard_visible(s) {
        wizard_view(s)
    } else if s.settings.open {
        settings_view(s)
    } else {
        chat_view(s)
    }
}

fn title(label: impl Into<String>, size: rune::TextStyle) -> El {
    text(label.into()).font(size).color(c!(theme::TEXT_PRIMARY))
}

fn muted(label: impl Into<String>) -> El {
    text(label.into())
        .font(theme::LABEL)
        .color(c!(theme::TEXT_MUTED))
        .wrap()
}

fn primary_button(
    key: &'static str,
    label: &'static str,
    disabled: bool,
    on_press: impl Fn(&mut State) + 'static,
) -> El {
    let base = el()
        .key(key)
        .role("button")
        .label(label)
        .h(38.0)
        .px(18.0)
        .center()
        .radius(19.0)
        .fill(if disabled {
            c!(theme::ACTION_LIGHT).alpha(0.35)
        } else {
            c!(theme::ACTION_LIGHT)
        })
        .focusable(!disabled)
        .cursor(Cursor::Pointer)
        .child(
            text(label)
                .font(theme::BUTTON)
                .color(c!(theme::TEXT_INVERSE)),
        );
    if disabled {
        base.disabled(true).dim(0.65)
    } else {
        base.hover_fill(c!(theme::ACTION_LIGHT_HOVER))
            .press_fill(c!(theme::ACTION_LIGHT_PRESS))
            .on_press(on_press)
    }
}

fn subtle_button(
    key: &'static str,
    label: impl Into<String> + 'static,
    on_press: impl Fn(&mut State) + 'static,
) -> El {
    text(label.into())
        .key(key)
        .font(theme::LABEL)
        .color(c!(theme::TEXT_MUTED))
        .cursor(Cursor::Pointer)
        .on_press(on_press)
}

fn input_shell(field: El) -> El {
    field
        .w_full()
        .h(42.0)
        .px(13.0)
        .py(11.0)
        .radius(12.0)
        .fill(c!(theme::BG_SURFACE))
        .border(1.0, c!(theme::HAIRLINE))
        .color(c!(theme::TEXT_PRIMARY))
        .caret(c!(theme::ACCENT), c!(theme::BG_SELECTED))
}

fn login_submit(s: &mut State) {
    match s.login_step.clone() {
        Some(LoginStep::ApiId) => {
            if s.login_api_id.text.trim().is_empty() {
                s.status = "Enter your Telegram API id.".into();
            } else {
                s.status.clear();
                s.login_step = Some(LoginStep::ApiHash);
            }
        }
        Some(LoginStep::ApiHash) => {
            if s.login_api_hash.text.trim().is_empty() {
                s.status = "Enter your Telegram API hash.".into();
            } else {
                send_cmd(
                    s,
                    Cmd::Configure {
                        api_id: s.login_api_id.text.trim().to_string(),
                        api_hash: s.login_api_hash.text.trim().to_string(),
                    },
                );
                s.login_step = Some(LoginStep::Busy);
            }
        }
        Some(LoginStep::Phone) => {
            let phone = s.login_phone.text.trim().to_string();
            if phone.is_empty() {
                s.status = "Enter your phone number.".into();
            } else {
                send_cmd(s, Cmd::LoginPhone(phone));
                s.login_step = Some(LoginStep::Busy);
            }
        }
        Some(LoginStep::Code { .. }) => {
            let code = s.login_code.text.trim().to_string();
            if code.is_empty() {
                s.status = "Enter the login code.".into();
            } else {
                send_cmd(s, Cmd::LoginCode(code));
                s.login_step = Some(LoginStep::Busy);
            }
        }
        Some(LoginStep::Password) => {
            if s.login_password.text.is_empty() {
                s.status = "Enter your two-factor password.".into();
            } else {
                send_cmd(s, Cmd::LoginPassword(s.login_password.text.clone()));
                s.login_step = Some(LoginStep::Busy);
            }
        }
        Some(LoginStep::Busy) | None => {}
    }
}

fn onboarding_view(s: &State) -> El {
    let step = s.login_step.clone().unwrap_or(LoginStep::Busy);
    let mut card = col()
        .key("onboarding-card")
        .w(420.0)
        .padding(26.0)
        .gap(13.0)
        .radius(18.0)
        .continuous_corners()
        .fill(c!(theme::BG_PANEL))
        .border(1.0, c!(theme::HAIRLINE))
        .child(
            row()
                .w_full()
                .justify_center()
                .child(avatar(s, "Verity", 52.0)),
        )
        .child(
            row()
                .w_full()
                .justify_center()
                .child(title("Connect Telegram", theme::TITLE)),
        )
        .child(muted(
            "Verity uses your Telegram account to read and write direct bot chats.",
        ));

    let input: Option<El> = match &step {
        LoginStep::ApiId => Some(input_shell(
            text_input(&s.login_api_id, theme::BODY)
                .key("login-input")
                .single_line()
                .label("Telegram API id")
                .placeholder("api_id", c!(theme::TEXT_MUTED))
                .on_edit(|s: &mut State| &mut s.login_api_id)
                .on_submit(|s, _| login_submit(s)),
        )),
        LoginStep::ApiHash => Some(input_shell(
            text_input(&s.login_api_hash, theme::BODY)
                .key("login-input")
                .single_line()
                .secure()
                .label("Telegram API hash")
                .placeholder("api_hash", c!(theme::TEXT_MUTED))
                .on_edit(|s: &mut State| &mut s.login_api_hash)
                .on_submit(|s, _| login_submit(s)),
        )),
        LoginStep::Phone => Some(input_shell(
            text_input(&s.login_phone, theme::BODY)
                .key("login-input")
                .single_line()
                .label("Phone number")
                .placeholder("+1 555 0100", c!(theme::TEXT_MUTED))
                .on_edit(|s: &mut State| &mut s.login_phone)
                .on_submit(|s, _| login_submit(s)),
        )),
        LoginStep::Code { .. } => Some(input_shell(
            text_input(&s.login_code, theme::BODY)
                .key("login-input")
                .single_line()
                .label("Login code")
                .placeholder("12345", c!(theme::TEXT_MUTED))
                .on_edit(|s: &mut State| &mut s.login_code)
                .on_submit(|s, _| login_submit(s)),
        )),
        LoginStep::Password => Some(input_shell(
            text_input(&s.login_password, theme::BODY)
                .key("login-input")
                .single_line()
                .secure()
                .label("Two-factor password")
                .placeholder("password", c!(theme::TEXT_MUTED))
                .on_edit(|s: &mut State| &mut s.login_password)
                .on_submit(|s, _| login_submit(s)),
        )),
        LoginStep::Busy => None,
    };

    match &step {
        LoginStep::ApiId => {
            card = card.child(muted(
                "Create credentials at my.telegram.org, then enter the numeric API id.",
            ));
        }
        LoginStep::ApiHash => {
            card = card.child(muted("Now paste the API hash for those credentials."));
        }
        LoginStep::Phone => {
            card = card.child(muted(
                "Use the phone number of the Telegram account that will own the bots.",
            ));
        }
        LoginStep::Code { delivery, resend } => {
            card = card.child(muted(format!("Telegram sent the code by {delivery}.")));
            if let Some(next) = resend {
                card = card.child(
                    row()
                        .gap(6.0)
                        .center_y()
                        .child(muted(format!("Another channel is available: {next}.")))
                        .child(subtle_button("resend-code", "Resend code", |s| {
                            send_cmd(s, Cmd::LoginCode("resend".into()));
                            s.login_step = Some(LoginStep::Busy);
                        })),
                );
            }
        }
        LoginStep::Password => {
            card = card.child(muted("This account has two-factor authentication enabled."));
        }
        LoginStep::Busy => {
            card = card.child(muted("Working with Telegram…"));
        }
    }
    if let Some(input) = input {
        card = card.child(input);
    }
    if !s.status.is_empty() {
        card = card.child(
            text(s.status.clone())
                .key("login-status")
                .font(theme::LABEL)
                .color(c!(theme::ERROR))
                .wrap(),
        );
    }
    if !matches!(step, LoginStep::Busy) {
        card = card.child(primary_button("login-continue", "Continue", false, |s| {
            login_submit(s)
        }));
    }

    col()
        .w_full()
        .h_full()
        .center()
        .fill(c!(theme::BG_CANVAS))
        .child(card)
}

fn harness_info<'a>(s: &'a State, id: &str) -> Option<&'a HarnessInfo> {
    s.setup.harnesses.iter().find(|h| h.id == id)
}

fn open_wizard(s: &mut State) {
    s.setup.open = true;
    s.setup.skipped = false;
    s.setup.step = WizardStep::Harness;
    s.setup.error.clear();
    send_cmd(s, Cmd::DetectHarnesses);
}

fn cancel_wizard(s: &mut State) {
    s.setup.open = false;
    s.setup.skipped = true;
}

fn provider_for(s: &State) -> String {
    match s.setup.harness.as_str() {
        "agentastic" => "acp:agentastic acp".into(),
        "devin" => "acp:devin acp".into(),
        "pi" => "pi".into(),
        "echo" => "echo".into(),
        "claude-code-acp" => "acp:claude-code-acp".into(),
        "codex" => "acp:codex acp".into(),
        _ => format!("acp:{}", s.setup.custom_acp.text.trim()),
    }
}

fn wizard_continue(s: &mut State) {
    if s.setup.harness == "custom" && s.setup.custom_acp.text.trim().is_empty() {
        s.setup.error = "Enter the custom ACP command.".into();
        return;
    }
    s.setup.error.clear();
    s.setup.step = WizardStep::Source;
}

fn validate_details(s: &State) -> Result<(), String> {
    if s.setup.name.text.trim().is_empty() {
        return Err("Bot name cannot be empty.".into());
    }
    if s.setup.create_mode {
        let username = s.setup.username.text.trim();
        if username.is_empty() || !username.to_ascii_lowercase().ends_with("bot") {
            return Err("Username must end in 'bot'.".into());
        }
    } else if s.setup.token.text.trim().is_empty() {
        return Err("Token cannot be empty.".into());
    }
    if s.setup.harness == "custom" && s.setup.custom_acp.text.trim().is_empty() {
        return Err("Custom ACP command cannot be empty.".into());
    }
    Ok(())
}

fn submit_bot(s: &mut State) {
    if let Err(error) = validate_details(s) {
        s.setup.error = error;
        return;
    }
    s.setup.error.clear();
    s.setup.busy = true;
    if s.setup.harness == "pi" {
        let bin = s.setup.pi_bin.text.trim();
        if !bin.is_empty() && bin != "pi" {
            send_cmd(s, Cmd::SetPiBin(bin.to_string()));
        }
    }
    let provider = provider_for(s);
    let model =
        (!s.setup.model.text.trim().is_empty()).then(|| s.setup.model.text.trim().to_string());
    let greeting = (!s.setup.greeting.text.trim().is_empty())
        .then(|| s.setup.greeting.text.trim().to_string());
    let instructions = s.setup.instructions.text.trim().to_string();
    let name = s.setup.name.text.trim().to_string();
    if s.setup.create_mode {
        send_cmd(
            s,
            Cmd::CreateBot {
                name,
                username: s
                    .setup
                    .username
                    .text
                    .trim()
                    .trim_start_matches('@')
                    .to_string(),
                instructions,
                provider,
                model,
                greeting,
            },
        );
    } else {
        send_cmd(
            s,
            Cmd::RegisterBot {
                name,
                token: s.setup.token.text.trim().to_string(),
                instructions,
                provider,
                model,
                greeting,
            },
        );
    }
}

fn wizard_view(s: &State) -> El {
    let mut card = col()
        .key("setup-wizard")
        .w(560.0)
        .padding(24.0)
        .gap(10.0)
        .radius(18.0)
        .continuous_corners()
        .fill(c!(theme::BG_PANEL))
        .border(1.0, c!(theme::HAIRLINE));

    match s.setup.step {
        WizardStep::Harness => card = wizard_harness(s, card),
        WizardStep::Source => card = wizard_source(s, card),
        WizardStep::Details => card = wizard_details(s, card),
    }

    col()
        .w_full()
        .h_full()
        .center()
        .fill(c!(theme::BG_CANVAS))
        .child(card)
}

fn wizard_harness(s: &State, mut card: El) -> El {
    card = card
        .child(title("Pick your agent harness", theme::TITLE))
        .child(muted(
            "Step 1 of 3 — choose what powers your bot's replies.",
        ));
    for id in HARNESS_IDS {
        let selected = s.setup.harness == id;
        let info = harness_info(s, id);
        let label = info.map(|h| h.label.clone()).unwrap_or_else(|| {
            if id == "custom" {
                "custom — any ACP command".into()
            } else {
                format!("{id} — detecting…")
            }
        });
        let (name, description) = label
            .split_once(" — ")
            .map(|(name, description)| (name.to_string(), description.to_string()))
            .unwrap_or((label.clone(), String::new()));
        let (status, status_color) = if id == "custom" {
            ("enter any ACP command".to_string(), c!(theme::TEXT_MUTED))
        } else if let Some(info) = info {
            if info.installed {
                (format!("✓ detected: {}", info.bin), c!(theme::SUCCESS))
            } else {
                (
                    format!("not detected — {}", info.note),
                    c!(theme::TEXT_MUTED),
                )
            }
        } else {
            ("detecting…".to_string(), c!(theme::TEXT_MUTED))
        };
        let secondary = if description.is_empty() {
            status.clone()
        } else {
            format!("{description} · {status}")
        };
        let center = col()
            .grow(1.0)
            .shrink()
            .min_w(0.0)
            .gap(2.0)
            .child(
                text(name)
                    .font(theme::BODY_MEDIUM)
                    .color(c!(theme::TEXT_PRIMARY))
                    .truncate(),
            )
            .child(
                text(secondary)
                    .font(theme::SMALL)
                    .color(status_color)
                    .truncate(),
            );
        let mut row_el = row()
            .key(format!("harness-{id}"))
            .w_full()
            .h(58.0)
            .px(10.0)
            .gap(10.0)
            .center_y()
            .radius(14.0)
            .continuous_corners()
            .fill(if selected {
                c!(theme::BG_SELECTED)
            } else {
                c!(theme::BG_SURFACE)
            })
            .hover_fill(if selected {
                c!(theme::BG_SELECTED)
            } else {
                c!(theme::BG_SURFACE_HOVER)
            })
            .border(
                1.0,
                if selected {
                    c!(theme::SEPARATOR)
                } else {
                    c!(theme::HAIRLINE)
                },
            )
            .cursor(Cursor::Pointer)
            .child(avatar(s, id, 34.0))
            .child(center);
        if id != "custom" && info.is_some_and(|info| !info.installed && info.installable) {
            let installing = s.setup.installing.as_deref() == Some(id);
            let label = if installing {
                "Installing…"
            } else {
                "Install"
            };
            let id_owned = id.to_string();
            row_el = row_el.child(
                el().key(format!("install-{id}"))
                    .role("button")
                    .px(11.0)
                    .h(28.0)
                    .center()
                    .radius(14.0)
                    .fill(c!(theme::BG_RAISED))
                    .border(1.0, c!(theme::SEPARATOR))
                    .disabled(installing)
                    .dim(if installing { 0.55 } else { 1.0 })
                    .cursor(Cursor::Pointer)
                    .child(
                        text(label)
                            .font(theme::SMALL)
                            .color(c!(theme::TEXT_PRIMARY)),
                    )
                    .on_press(move |s: &mut State| {
                        s.setup.installing = Some(id_owned.clone());
                        send_cmd(s, Cmd::InstallHarness(id_owned.clone()));
                    }),
            );
        } else {
            row_el = row_el.child(
                el().px(10.0)
                    .h(26.0)
                    .center()
                    .radius(13.0)
                    .fill(if selected {
                        c!(theme::ACTION_LIGHT)
                    } else {
                        c!(theme::BG_RAISED)
                    })
                    .child(
                        text(if selected { "Selected" } else { "Choose" })
                            .font(theme::SMALL)
                            .color(if selected {
                                c!(theme::TEXT_INVERSE)
                            } else {
                                c!(theme::TEXT_MUTED)
                            }),
                    ),
            );
        }
        let id_owned = id.to_string();
        card = card.child(row_el.on_press(move |s: &mut State| {
            s.setup.harness = id_owned.clone();
            s.setup.error.clear();
        }));
    }

    if s.setup.harness == "pi" {
        card = card.child(input_shell(
            text_input(&s.setup.pi_bin, theme::BODY)
                .key("pi-bin-input")
                .single_line()
                .label("pi binary")
                .placeholder("pi binary (default: pi)", c!(theme::TEXT_MUTED))
                .on_edit(|s: &mut State| &mut s.setup.pi_bin),
        ));
    }
    if s.setup.harness == "custom" {
        card = card.child(input_shell(
            text_input(&s.setup.custom_acp, theme::BODY)
                .key("custom-acp-input")
                .single_line()
                .label("ACP command")
                .placeholder("ACP command (e.g. claude-code-acp)", c!(theme::TEXT_MUTED))
                .on_edit(|s: &mut State| &mut s.setup.custom_acp),
        ));
    }
    if s.setup.installing.is_some() && !s.status.is_empty() {
        card = card.child(muted(s.status.clone()));
    }
    if !s.setup.error.is_empty() {
        card = card.child(
            text(s.setup.error.clone())
                .key("wizard-error")
                .font(theme::LABEL)
                .color(c!(theme::ERROR)),
        );
    }
    let cancel_label = if s.dms.is_empty() {
        "skip setup for now"
    } else {
        "cancel"
    };
    card.child(
        row()
            .w_full()
            .justify_between()
            .center_y()
            .child(subtle_button("wizard-skip", cancel_label, cancel_wizard))
            .child(primary_button(
                "wizard-continue",
                "Continue",
                false,
                wizard_continue,
            )),
    )
}

fn option_card(
    key: &'static str,
    title_text: &'static str,
    body: &'static str,
    create: bool,
) -> El {
    col()
        .key(key)
        .w_full()
        .padding(15.0)
        .gap(5.0)
        .radius(14.0)
        .continuous_corners()
        .fill(c!(theme::BG_SURFACE))
        .hover_fill(c!(theme::BG_SURFACE_HOVER))
        .border(1.0, c!(theme::HAIRLINE))
        .cursor(Cursor::Pointer)
        .child(
            text(title_text)
                .font(theme::BODY_MEDIUM)
                .color(c!(theme::TEXT_PRIMARY)),
        )
        .child(muted(body))
        .on_press(move |s: &mut State| {
            s.setup.create_mode = create;
            s.setup.step = WizardStep::Details;
            s.setup.error.clear();
        })
}

fn wizard_source(_s: &State, card: El) -> El {
    card.child(title("Now, your bot", theme::TITLE))
        .child(muted(
            "Step 2 of 3 — create a fresh Telegram bot or connect one you already own.",
        ))
        .child(option_card(
            "source-create",
            "Create a new bot",
            "the app talks to @BotFather for you",
            true,
        ))
        .child(option_card(
            "source-register",
            "Register an existing token",
            "you already have a token from @BotFather",
            false,
        ))
        .child(subtle_button("wizard-back", "← back", |s| {
            s.setup.step = WizardStep::Harness
        }))
}

fn wizard_details(s: &State, mut card: El) -> El {
    let create = s.setup.create_mode;
    card = card
        .child(title(
            if create {
                "Create your bot"
            } else {
                "Register your bot"
            },
            theme::TITLE,
        ))
        .child(muted(format!("Step 3 of 3 — provider {}", provider_for(s))))
        .child(input_shell(
            text_input(&s.setup.name, theme::BODY)
                .key("bot-name-input")
                .single_line()
                .label("Bot name")
                .placeholder("bot name", c!(theme::TEXT_MUTED))
                .on_edit(|s: &mut State| &mut s.setup.name),
        ));
    if create {
        card = card.child(input_shell(
            text_input(&s.setup.username, theme::BODY)
                .key("bot-username-input")
                .single_line()
                .label("Bot username")
                .placeholder("username — must end in 'bot'", c!(theme::TEXT_MUTED))
                .on_edit(|s: &mut State| &mut s.setup.username),
        ));
    } else {
        card = card.child(input_shell(
            text_input(&s.setup.token, theme::BODY)
                .key("bot-token-input")
                .single_line()
                .secure()
                .label("Bot token")
                .placeholder("token from @BotFather", c!(theme::TEXT_MUTED))
                .on_edit(|s: &mut State| &mut s.setup.token),
        ));
    }

    card = card.child(subtle_button(
        "wizard-optional-toggle",
        "＋ personality, model and greeting (optional)",
        |s| s.setup.optional_open = !s.setup.optional_open,
    ));
    if s.setup.optional_open {
        card = card
            .child(input_shell(
                text_input(&s.setup.instructions, theme::BODY)
                    .key("bot-instructions-input")
                    .single_line()
                    .label("Instructions")
                    .placeholder("instructions", c!(theme::TEXT_MUTED))
                    .on_edit(|s: &mut State| &mut s.setup.instructions),
            ))
            .child(input_shell(
                text_input(&s.setup.model, theme::BODY)
                    .key("bot-model-input")
                    .single_line()
                    .label("Model override")
                    .placeholder("model override", c!(theme::TEXT_MUTED))
                    .on_edit(|s: &mut State| &mut s.setup.model),
            ))
            .child(input_shell(
                text_input(&s.setup.greeting, theme::BODY)
                    .key("bot-greeting-input")
                    .single_line()
                    .label("Greeting")
                    .placeholder("greeting", c!(theme::TEXT_MUTED))
                    .on_edit(|s: &mut State| &mut s.setup.greeting),
            ));
    }
    if !s.setup.error.is_empty() {
        card = card.child(
            text(s.setup.error.clone())
                .key("wizard-error")
                .font(theme::LABEL)
                .color(c!(theme::ERROR))
                .wrap(),
        );
    }
    if !s.status.is_empty() && s.setup.busy {
        card = card.child(muted(s.status.clone()));
    }
    card.child(
        row()
            .w_full()
            .justify_between()
            .center_y()
            .child(subtle_button("wizard-back", "← back", |s| {
                s.setup.step = WizardStep::Source
            }))
            .child(primary_button(
                "wizard-submit",
                if create { "Create bot" } else { "Register bot" },
                s.setup.busy,
                submit_bot,
            )),
    )
}

fn avatar_fallback(label: &str, size: f32) -> El {
    let initial = label
        .trim_start_matches('@')
        .chars()
        .next()
        .unwrap_or('?')
        .to_uppercase()
        .to_string();
    el().size(size, size)
        .radius(size / 2.0)
        .fill(c!(theme::BG_SURFACE))
        .border(1.0, c!(theme::HAIRLINE))
        .center()
        .child(
            text(initial)
                .font(if size < 34.0 {
                    theme::LABEL
                } else {
                    theme::BODY_MEDIUM
                })
                .color(c!(theme::TEXT_MUTED)),
        )
}

fn avatar(s: &State, label: &str, size: f32) -> El {
    let Some(cache) = &s.image_cache else {
        return avatar_fallback(label, size);
    };
    let Some(image) = s.avatars.image(cache, label, size) else {
        return avatar_fallback(label, size);
    };
    if image.size().is_some() {
        el().size(size, size).pixels(image.pixels())
    } else {
        avatar_fallback(label, size)
    }
}

fn select_dm(s: &mut State, user_id: i64) {
    let sel = Sel::Dm(user_id);
    if s.selected != Some(sel) {
        s.selected = Some(sel);
        s.messages.clear();
    }
    send_cmd(s, Cmd::Select(sel));
}

fn sidebar(s: &State) -> El {
    let search = row().w_full().px(10.0).pt(10.0).pb(8.0).child(
        text_input(&s.search, theme::BODY)
            .key("sidebar-search")
            .single_line()
            .label("Search agents")
            .placeholder("Search", c!(theme::TEXT_MUTED))
            .color(c!(theme::TEXT_PRIMARY))
            .caret(c!(theme::ACCENT), c!(theme::BG_SELECTED))
            .w_full()
            .h(36.0)
            .px(12.0)
            .py(8.0)
            .radius(18.0)
            .fill(c!(theme::BG_SURFACE))
            .border(1.0, c!(theme::HAIRLINE))
            .on_edit(|s: &mut State| &mut s.search),
    );

    let mut list = col()
        .key("bot-list")
        .w_full()
        .grow(1.0)
        .shrink()
        .min_h(0.0)
        .scroll(ScrollSpec::default())
        .px(8.0)
        .py(2.0)
        .gap(2.0);
    let query = s.search.text.trim().to_lowercase();
    let mut shown = 0usize;
    for dm in &s.dms {
        if !query.is_empty() && !dm.label.to_lowercase().contains(&query) {
            continue;
        }
        shown += 1;
        let active = s.selected == Some(Sel::Dm(dm.user_id));
        let user_id = dm.user_id;
        let label = dm.label.trim_start_matches('@').to_string();
        let mut row_content = row()
            .w_full()
            .h(46.0)
            .px(8.0)
            .gap(10.0)
            .center_y()
            .child(avatar(s, &dm.label, 32.0))
            .child(
                col().grow(1.0).shrink().min_w(0.0).child(
                    text(label)
                        .font(theme::BODY_MEDIUM)
                        .color(c!(theme::TEXT_PRIMARY))
                        .truncate(),
                ),
            );
        if !dm.available {
            row_content =
                row_content.child(el().size(7.0, 7.0).radius(3.5).fill(c!(theme::TEXT_FAINT)));
        }
        list = list.child(
            row_content
                .key(format!("dm-{user_id}"))
                .radius(12.0)
                .continuous_corners()
                .fill(if active {
                    c!(theme::BG_SELECTED)
                } else {
                    c!(theme::BG_CANVAS)
                })
                .hover_fill(if active {
                    c!(theme::BG_SELECTED)
                } else {
                    c!(theme::BG_SURFACE)
                })
                .cursor(Cursor::Pointer)
                .dim(if dm.available { 1.0 } else { 0.62 })
                .on_press(move |s: &mut State| select_dm(s, user_id)),
        );
    }
    if shown == 0 {
        let mut empty = col().w_full().center().py(28.0).gap(4.0);
        if s.dms.is_empty() {
            empty = empty
                .child(
                    text("No agents yet")
                        .font(theme::BODY_MEDIUM)
                        .color(c!(theme::TEXT_PRIMARY)),
                )
                .child(
                    text("Your main agent creates more agents — ask it.")
                        .font(theme::SMALL)
                        .color(c!(theme::TEXT_MUTED)),
                )
                .child(el().h(6.0))
                .child(primary_button(
                    "setup-main-agent",
                    "Set up main agent",
                    false,
                    open_wizard,
                ));
        } else {
            empty = empty
                .child(
                    text("No matches")
                        .font(theme::BODY_MEDIUM)
                        .color(c!(theme::TEXT_PRIMARY)),
                )
                .child(
                    text("Adjust the search.")
                        .font(theme::SMALL)
                        .color(c!(theme::TEXT_MUTED)),
                );
        }
        list = list.child(empty);
    }

    col()
        .key("sidebar")
        .w(280.0)
        .h_full()
        .fill(c!(theme::BG_CANVAS))
        .border_sides([0.0, 1.0, 0.0, 0.0], c!(theme::HAIRLINE))
        .child(search)
        .child(list)
}

struct FmtParts {
    spans: Vec<Span>,
    links: Vec<Link>,
    strikes: Vec<(usize, usize, Option<rune::Color>)>,
}

fn fmt_spans(
    msg_id: i32,
    text: &str,
    spans: &[(usize, FmtSpan)],
    revealed: &HashSet<(i32, usize)>,
    outgoing: bool,
) -> FmtParts {
    let primary = if outgoing {
        c!(theme::TEXT_INVERSE)
    } else {
        c!(theme::TEXT_PRIMARY)
    };
    let muted = if outgoing {
        c!(theme::TEXT_OUT_SUBTLE)
    } else {
        c!(theme::TEXT_MUTED)
    };
    let link_color = if outgoing {
        c!(theme::LINK_OUT)
    } else {
        c!(theme::LINK_IN)
    };
    let code_bg = if outgoing {
        c!(theme::CODE_BG_OUT)
    } else {
        c!(theme::CODE_BG)
    };
    let spoiler_bg = if outgoing {
        c!(theme::SPOILER_BG_OUT)
    } else {
        c!(theme::SPOILER_BG)
    };
    let mut out = Vec::new();
    let mut links = Vec::new();
    let mut strikes = Vec::new();
    for (orig_start, span) in spans {
        let start = span.start.min(text.len());
        let end = (span.start + span.len).min(text.len());
        if start >= end || !text.is_char_boundary(start) || !text.is_char_boundary(end) {
            continue;
        }
        let mut rune_span = Span::new(start, end);
        match span.kind {
            FmtKind::Bold => rune_span = rune_span.bold(),
            FmtKind::Italic => rune_span = rune_span.italic(),
            FmtKind::Underline => rune_span = rune_span.underline(primary),
            FmtKind::Strike => strikes.push((start, end, None)),
            FmtKind::Code | FmtKind::Pre => {
                rune_span = rune_span.mono().bg(code_bg, 3.0);
            }
            FmtKind::Blockquote => {
                rune_span = rune_span.italic().color(muted);
            }
            FmtKind::Link => {
                rune_span = rune_span.color(link_color).underline(link_color);
                if let Some(url) = &span.url {
                    links.push(Link::new(start..end, url.clone()).href(url.clone()));
                }
            }
            FmtKind::Accent | FmtKind::CustomEmoji => {
                rune_span = rune_span.color(link_color);
            }
            FmtKind::Spoiler => {
                let key = (msg_id, *orig_start);
                if revealed.contains(&key) {
                    rune_span = rune_span.color(primary);
                } else {
                    rune_span = rune_span.color(spoiler_bg).bg(spoiler_bg, 2.0);
                    links.push(Link::new(
                        start..end,
                        format!("spoiler:{msg_id}:{orig_start}"),
                    ));
                }
            }
        }
        out.push(rune_span);
    }
    FmtParts {
        spans: out,
        links,
        strikes,
    }
}

fn link_pressed(s: &mut State, id: &str) {
    if let Some(rest) = id.strip_prefix("spoiler:") {
        let mut parts = rest.split(':');
        if let (Some(Ok(msg_id)), Some(Ok(start))) = (
            parts.next().map(str::parse::<i32>),
            parts.next().map(str::parse::<usize>),
        ) {
            s.revealed_spoilers.insert((msg_id, start));
        }
    } else {
        worker::open_url(id);
    }
}

fn text_block(
    s: &State,
    msg: &TopicMessage,
    body: &str,
    spans: &[(usize, FmtSpan)],
    outgoing: bool,
) -> El {
    let parts = fmt_spans(msg.id, body, spans, &s.revealed_spoilers, outgoing);
    let mut out = rich(body.to_string(), parts.spans)
        .font(theme::BODY)
        .color(if outgoing {
            c!(theme::TEXT_INVERSE)
        } else {
            c!(theme::TEXT_PRIMARY)
        })
        .selectable(true)
        .wrap()
        .strikes(parts.strikes)
        .on_link(|s: &mut State, id, _| link_pressed(s, id));
    for link in parts.links {
        out = out.link(link);
    }
    out
}

fn math_block(s: &State, tex: &str, display: bool, outgoing: bool) -> El {
    match s.math.ensure(tex, display, !outgoing) {
        MathVisual::Ready {
            image,
            width,
            height,
        } => {
            let mut w = width as f32 / 2.0;
            let mut h = height as f32 / 2.0;
            if w > 500.0 {
                let scale = 500.0 / w;
                w = 500.0;
                h *= scale;
            }
            el().key(format!("math-{}", tex.len()))
                .size(w.max(1.0), h.max(1.0))
                .max_w(500.0)
                .pixels(image.pixels())
        }
        MathVisual::Loading => text("rendering math…")
            .font(theme::LABEL)
            .color(if outgoing {
                c!(theme::TEXT_OUT_SUBTLE)
            } else {
                c!(theme::TEXT_MUTED)
            }),
        MathVisual::Failed => text(tex.to_string())
            .font(theme::MONO)
            .color(if outgoing {
                c!(theme::TEXT_OUT_SUBTLE)
            } else {
                c!(theme::TEXT_MUTED)
            })
            .wrap(),
    }
}

fn reaction_pill(msg_id: i32, emoji: &str, count: i32, chosen: bool, outgoing: bool) -> El {
    let label = if count > 1 {
        format!("{emoji} {count}")
    } else {
        emoji.to_string()
    };
    let emoji_owned = emoji.to_string();
    el().key(format!("reaction-{msg_id}-{emoji}"))
        .role("button")
        .px(7.0)
        .h(23.0)
        .center()
        .radius(11.5)
        .fill(if chosen {
            if outgoing {
                c!(theme::REACTION_CHOSEN_OUT)
            } else {
                c!(theme::REACTION_CHOSEN)
            }
        } else if outgoing {
            c!(theme::REACTION_BG_OUT)
        } else {
            c!(theme::REACTION_BG)
        })
        .cursor(Cursor::Pointer)
        .child(text(label).font(theme::SMALL).color(if outgoing {
            c!(theme::TEXT_INVERSE)
        } else {
            c!(theme::TEXT_PRIMARY)
        }))
        .on_press(move |s: &mut State| {
            send_cmd(
                s,
                Cmd::React {
                    msg_id,
                    emoji: emoji_owned.clone(),
                    chosen,
                },
            )
        })
}

fn bubble(s: &State, msg: &TopicMessage) -> El {
    let outgoing = msg.sender_id.is_some() && msg.sender_id == s.me;
    let mut content = col().gap(5.0).shrink().min_w(0.0);
    for block in split_math(msg) {
        match block {
            Blk::Text { text: body, spans } => {
                content = content.child(text_block(s, msg, &body, &spans, outgoing));
            }
            Blk::Math { tex, display } => {
                let rendered = math_block(s, &tex, display, outgoing);
                content = content.child(if display {
                    row().w_full().justify_center().child(rendered)
                } else {
                    row().child(rendered)
                });
            }
        }
    }

    if !msg.reactions.is_empty() {
        let mut meta = row().gap(4.0).center_y();
        for reaction in &msg.reactions {
            meta = meta.child(reaction_pill(
                msg.id,
                &reaction.emoji,
                reaction.count,
                reaction.chosen,
                outgoing,
            ));
        }
        content = content.child(meta);
    }

    let bubble = col()
        .key(format!("message-{}", msg.id))
        .w_fit()
        .max_w(540.0)
        .px(13.0)
        .py(9.0)
        .fill(if outgoing {
            c!(theme::BUBBLE_OUT)
        } else {
            c!(theme::BUBBLE_IN)
        })
        .corners(if outgoing {
            theme::CORNERS_OUT
        } else {
            theme::CORNERS_IN
        })
        .continuous_corners()
        .child(content);
    row().w_full().justify_end_if(outgoing).child(bubble)
}

trait JustifyEndIf {
    fn justify_end_if(self, yes: bool) -> Self;
}
impl JustifyEndIf for El {
    fn justify_end_if(self, yes: bool) -> Self {
        if yes {
            self.justify_end()
        } else {
            self
        }
    }
}

fn composer_view(s: &State) -> El {
    let placeholder = if s.pending_files.is_empty() {
        s.selected
            .and_then(|sel| match sel {
                Sel::Dm(user_id) => s.dms.iter().find(|dm| dm.user_id == user_id),
            })
            .map(|dm| format!("Message {}", dm.label.trim_start_matches('@')))
            .unwrap_or_else(|| "Message".into())
    } else {
        "Add a caption…".into()
    };
    let input = text_input(&s.composer, theme::BODY)
        .key("composer")
        .label("Message")
        .placeholder(placeholder, c!(theme::TEXT_MUTED))
        .color(c!(theme::TEXT_PRIMARY))
        .caret(c!(theme::ACCENT), c!(theme::BG_SELECTED))
        .px(5.0)
        .py(6.0)
        .on_edit(|s: &mut State| &mut s.composer)
        .on_submit(|s, _| send_composer(s));
    let input = auto_grow(input, 1, 4).grow(1.0).shrink().min_w(0.0);

    let capsule = row()
        .key("composer-capsule")
        .w_full()
        .min_h(48.0)
        .px(7.0)
        .py(6.0)
        .gap(6.0)
        .center_y()
        .radius(24.0)
        .continuous_corners()
        .fill(c!(theme::BG_COMPOSER))
        .border(1.0, c!(theme::HAIRLINE))
        .child(
            el().key("composer-plus")
                .role("button")
                .label("Attach files")
                .size(32.0, 32.0)
                .radius(16.0)
                .center()
                .fill(c!(theme::BG_RAISED))
                .hover_fill(c!(theme::BG_SURFACE_HOVER))
                .cursor(Cursor::Pointer)
                .child(text("+").font(theme::TITLE).color(c!(theme::TEXT_PRIMARY)))
                .on_press_tx(|_: &mut State, tx: &mut Tx| {
                    let options = rune::FileDialogOptions {
                        title: "Attach files".into(),
                        ..Default::default()
                    };
                    tx.open_files(options, |s: &mut State, result, _| match result {
                        Ok(Some(paths)) => s.pending_files.extend(paths),
                        Ok(None) => {}
                        Err(e) => s.status = format!("file picker: {e}"),
                    });
                }),
        )
        .child(input)
        .child(
            el().key("send-button")
                .role("button")
                .label("Send")
                .size(34.0, 34.0)
                .radius(17.0)
                .center()
                .fill(c!(theme::ACTION_LIGHT))
                .hover_fill(c!(theme::ACTION_LIGHT_HOVER))
                .press_fill(c!(theme::ACTION_LIGHT_PRESS))
                .cursor(Cursor::Pointer)
                .child(
                    text("↑")
                        .font(theme::BODY_MEDIUM)
                        .color(c!(theme::TEXT_INVERSE)),
                )
                .on_press(send_composer),
        );

    row()
        .key("composer-row")
        .w_full()
        .px(18.0)
        .py(10.0)
        .center_y()
        .child(capsule)
}

fn attachment_tray(s: &State) -> Option<El> {
    if s.pending_files.is_empty() {
        return None;
    }
    let mut tray = row()
        .key("attach-tray")
        .w_full()
        .h(30.0)
        .px(20.0)
        .pb(2.0)
        .gap(6.0)
        .center_y();
    for (i, path) in s.pending_files.iter().enumerate() {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "file".into());
        tray = tray.child(
            row()
                .key(format!("attach-{i}"))
                .h(26.0)
                .px(9.0)
                .gap(6.0)
                .center_y()
                .radius(13.0)
                .fill(c!(theme::BG_SURFACE))
                .border(1.0, c!(theme::HAIRLINE))
                .child(
                    text(name)
                        .font(theme::SMALL)
                        .color(c!(theme::TEXT_PRIMARY))
                        .truncate(),
                )
                .child(
                    el().key(format!("attach-remove-{i}"))
                        .role("button")
                        .label("Remove attachment")
                        .size(16.0, 16.0)
                        .radius(8.0)
                        .center()
                        .hover_fill(c!(theme::BG_SURFACE_HOVER))
                        .cursor(Cursor::Pointer)
                        .child(text("✕").font(theme::SMALL).color(c!(theme::TEXT_MUTED)))
                        .on_press(move |s: &mut State| {
                            if i < s.pending_files.len() {
                                s.pending_files.remove(i);
                            }
                        }),
                ),
        );
    }
    Some(tray)
}

fn send_composer(s: &mut State) {
    let message = s.composer.text.trim().to_string();
    if !s.pending_files.is_empty() {
        let paths = std::mem::take(&mut s.pending_files);
        send_cmd(
            s,
            Cmd::SendFiles {
                paths,
                caption: message,
            },
        );
    } else if !message.is_empty() {
        send_cmd(s, Cmd::Send(message));
    } else {
        return;
    }
    s.composer.text.clear();
    s.composer.sync_invariants();
}

fn chat_view(s: &State) -> El {
    let selected_dm = s.selected.and_then(|sel| match sel {
        Sel::Dm(user_id) => s.dms.iter().find(|d| d.user_id == user_id),
    });
    let header_label = selected_dm
        .map(|d| d.label.clone())
        .unwrap_or_else(|| "Select a bot".into());
    let display_label = header_label.trim_start_matches('@').to_string();
    let header = row()
        .key("chat-header")
        .w_full()
        .h(52.0)
        .px(16.0)
        .gap(9.0)
        .center_y()
        .fill(c!(theme::BG_CANVAS))
        .border_sides([0.0, 0.0, 1.0, 0.0], c!(theme::HAIRLINE))
        .child(avatar(s, &header_label, 30.0))
        .child(
            text(display_label)
                .font(theme::TITLE)
                .color(c!(theme::TEXT_PRIMARY))
                .truncate(),
        )
        .child(el().grow(1.0))
        .child(subtle_button("open-settings", "⚙ settings", |s| {
            open_settings(s);
        }));

    let mut messages = col()
        .key("messages")
        .w_full()
        .grow(1.0)
        .shrink()
        .min_h(0.0)
        .scroll(ScrollSpec::stick_bottom())
        .px(26.0)
        .py(14.0)
        .gap(8.0)
        .selection_group(true);
    if s.messages.is_empty() {
        messages = messages.child(
            col()
                .w_full()
                .center()
                .py(36.0)
                .gap(6.0)
                .child(
                    text("No messages yet")
                        .font(theme::BODY_MEDIUM)
                        .color(c!(theme::TEXT_PRIMARY)),
                )
                .child(
                    text("Write below to start the direct bot chat.")
                        .font(theme::LABEL)
                        .color(c!(theme::TEXT_MUTED)),
                ),
        );
    } else {
        let mut previous_date = None;
        for msg in &s.messages {
            let show_time = previous_date.is_none_or(|prev| msg.date - prev >= 600);
            if show_time {
                messages = messages.child(
                    row().w_full().justify_center().py(4.0).child(
                        text(worker::hhmm(msg.date))
                            .font(theme::SMALL)
                            .color(c!(theme::TEXT_FAINT)),
                    ),
                );
            }
            previous_date = Some(msg.date);
            messages = messages.child(bubble(s, msg));
        }
    }

    let mut main = col()
        .key("main-column")
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .min_h(0.0)
        .h_full()
        .fill(c!(theme::BG_CANVAS))
        .child(header)
        .child(messages);
    if let Some(tray) = attachment_tray(s) {
        main = main.child(tray);
    }
    main = main.child(composer_view(s));
    if !s.status.is_empty() {
        main = main.child(
            row()
                .key("status-bar")
                .w_full()
                .px(14.0)
                .py(5.0)
                .fill(c!(theme::BG_CANVAS))
                .border_sides([1.0, 0.0, 0.0, 0.0], c!(theme::HAIRLINE))
                .child(
                    text(s.status.clone())
                        .font(theme::SMALL)
                        .color(c!(theme::TEXT_MUTED))
                        .truncate(),
                ),
        );
    }

    row()
        .w_full()
        .h_full()
        .fill(c!(theme::BG_CANVAS))
        .child(sidebar(s))
        .child(main)
}

pub fn on_key(s: &mut State, ev: &KeyEvent, _: &mut Tx) -> bool {
    if ev.is_command('r') {
        send_cmd(s, Cmd::Refresh);
        return true;
    }
    if s.login_step.is_none() && !wizard_visible(s) && s.composer.text.trim().is_empty() {
        let delta = match ev.key {
            Key::Up => -1,
            Key::Down => 1,
            _ => return false,
        };
        if s.dms.is_empty() {
            return false;
        }
        let current = s
            .selected
            .and_then(|sel| match sel {
                Sel::Dm(id) => s.dms.iter().position(|d| d.user_id == id),
            })
            .unwrap_or(0) as isize;
        let len = s.dms.len() as isize;
        let next = (current + delta).rem_euclid(len) as usize;
        let user_id = s.dms[next].user_id;
        select_dm(s, user_id);
        true
    } else {
        false
    }
}
