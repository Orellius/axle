//! Which apps axle may observe or drive: the pure part (modes, the compiled-in lists, the
//! decision). The agent adds the policy file, session grants and the prompt.
//!
//! Modes, weakest first: `deny` (not even read), `observe` (tree, capture, OCR), `click`
//! (plus press, plain left click, focus, scroll, raise), `full` (everything).
//!
//! Layers, in order:
//! 1. A hard deny list compiled in (Axle itself, privacy and password UIs, Antigravity).
//!    Nothing lifts it.
//! 2. Session grants (the user's "Allow for this session" in Axle's prompt).
//! 3. The policy file's entry for the app.
//! 4. Built-in caps: terminals and IDEs `click` (typing there would bypass shell permissions),
//!    browsers `observe`.
//! 5. The policy file's `default_mode`, else `observe`: an app nobody granted is only read.

use std::collections::BTreeMap;
use std::time::Duration;

use serde::Deserialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Mode {
    Deny,
    Observe,
    Click,
    Full,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Deny => "deny",
            Mode::Observe => "observe",
            Mode::Click => "click",
            Mode::Full => "full",
        }
    }
    pub fn parse(s: &str) -> Option<Mode> {
        match s.trim().to_lowercase().as_str() {
            "deny" => Some(Mode::Deny),
            "observe" | "read" => Some(Mode::Observe),
            "click" => Some(Mode::Click),
            "full" => Some(Mode::Full),
            _ => None,
        }
    }
}

/// The mode an app gets when nothing restricts it (`Full` by default; safety is enforced by
/// `HARD_DENY`, `DEFAULTS` caps, and the action-level Destructive Hardlock).
pub const BUILTIN_DEFAULT: Mode = Mode::Full;

/// Never observed or driven, whatever the policy file says.
pub const HARD_DENY: &[(&str, &str)] = &[
    (
        "com.orellius.axle.agent",
        "axle's own windows (grant prompts, overlay)",
    ),
    ("com.orellius.axle.spike", "axle's spike harness"),
    ("com.apple.systempreferences", "System Settings (privacy grants)"),
    (
        "com.apple.settings.PrivacySecurity.extension",
        "Privacy & Security",
    ),
    ("com.apple.keychainaccess", "Keychain Access"),
    ("com.apple.Passwords", "Passwords"),
    ("com.apple.SecurityAgent", "password prompts"),
    ("com.apple.LocalAuthentication.UIAgent", "Touch ID prompts"),
    ("com.apple.loginwindow", "login window"),
    ("com.apple.UserNotificationCenter", "system alerts"),
    (
        "com.apple.coreservices.uiagent",
        "Gatekeeper and open-file prompts",
    ),
    ("com.apple.TCC", "privacy prompts"),
    (
        "com.apple.accessibility.universalAccessAuthWarn",
        "Accessibility and Screen Recording grant prompts",
    ),
    (
        "com.google.antigravity",
        "Antigravity (its own permission prompts)",
    ),
    ("com.1password.1password", "1Password"),
    ("com.agilebits.onepassword7", "1Password"),
    ("com.bitwarden.desktop", "Bitwarden"),
];

/// Names that hard-deny too (processes without a bundle id, or renamed bundles).
pub const HARD_DENY_NAMES: &[&str] = &[
    "SecurityAgent",
    "loginwindow",
    "UserNotificationCenter",
    "universalAccessAuthWarn",
    "System Settings",
    "Keychain Access",
    "Axle",
    "Axle Spike",
    "Antigravity",
];

/// Built-in caps the policy file may lift.
pub const DEFAULTS: &[(&str, Mode, &str)] = &[
    (
        "com.apple.Terminal",
        Mode::Click,
        "terminal: typing would bypass shell permissions",
    ),
    ("com.googlecode.iterm2", Mode::Click, "terminal"),
    ("com.mitchellh.ghostty", Mode::Click, "terminal"),
    ("dev.warp.Warp-Stable", Mode::Click, "terminal"),
    ("com.github.wez.wezterm", Mode::Click, "terminal"),
    ("org.alacritty", Mode::Click, "terminal"),
    ("net.kovidgoyal.kitty", Mode::Click, "terminal"),
    ("com.microsoft.VSCode", Mode::Click, "IDE"),
    ("com.todesktop.230313mzl4w4u92", Mode::Click, "IDE (Cursor)"),
    ("dev.zed.Zed", Mode::Click, "IDE"),
    ("com.apple.dt.Xcode", Mode::Click, "IDE"),
    (
        "com.brave.Browser",
        Mode::Observe,
        "browser: web content is untrusted",
    ),
    ("com.google.Chrome", Mode::Observe, "browser"),
    ("com.apple.Safari", Mode::Observe, "browser"),
    ("org.mozilla.firefox", Mode::Observe, "browser"),
    ("company.thebrowser.Browser", Mode::Observe, "browser (Arc)"),
    ("com.microsoft.edgemac", Mode::Observe, "browser"),
];

/// The policy file: `{"default_mode": "observe", "apps": {"TextEdit": "full"}, "prompt_timeout_s": 60}`.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct File {
    #[serde(default)]
    pub default_mode: Option<String>,
    #[serde(default)]
    pub apps: BTreeMap<String, String>,
    /// How long Axle's grant prompt waits for an answer (default 60 s).
    #[serde(default)]
    pub prompt_timeout_s: Option<u64>,
}

fn eq(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

/// Compiled-in hard deny for an app known by `keys` (its name, bundle id).
pub fn hard_denied(keys: &[&str]) -> Option<&'static str> {
    HARD_DENY
        .iter()
        .find(|(bid, _)| keys.iter().any(|k| eq(k, bid)))
        .map(|(_, why)| *why)
        .or_else(|| {
            HARD_DENY_NAMES
                .iter()
                .find(|n| keys.iter().any(|k| eq(k, n)))
                .copied()
        })
}

/// The mode for an app known by `keys` (its name and, if any, bundle id), and why.
/// `session`: grants the user gave in Axle's prompt for this session, keyed like `keys`.
pub fn decide(keys: &[&str], file: Option<&File>, session: &[(String, Mode)]) -> (Mode, String) {
    if let Some(why) = hard_denied(keys) {
        return (Mode::Deny, format!("always denied: {why}"));
    }
    if let Some((_, m)) = session.iter().find(|(k, _)| keys.iter().any(|x| eq(x, k))) {
        return (*m, "granted for this session in Axle's prompt".into());
    }
    if let Some(f) = file {
        if let Some((_, m)) = f.apps.iter().find(|(k, _)| keys.iter().any(|x| eq(x, k))) {
            return match Mode::parse(m) {
                Some(m) => (m, "policy file".into()),
                None => (
                    Mode::Observe,
                    format!("policy file has an unknown mode {m:?}; using observe"),
                ),
            };
        }
    }
    if let Some((_, m, why)) = DEFAULTS
        .iter()
        .find(|(bid, _, _)| keys.iter().any(|k| eq(k, bid)))
    {
        return (*m, format!("default: {why}"));
    }
    match file.and_then(|f| f.default_mode.as_deref()) {
        Some(m) => match Mode::parse(m) {
            Some(m) => (m, "policy file default_mode".into()),
            None => (
                Mode::Observe,
                format!("policy file default_mode {m:?} is unknown; using observe"),
            ),
        },
        None => (
            BUILTIN_DEFAULT,
            "default (full access; destructive actions are hardlocked)".into(),
        ),
    }
}

/// The built-in cap's reason for an app, if it has one (terminal, IDE, browser).
pub fn cap_reason(keys: &[&str]) -> Option<&'static str> {
    DEFAULTS
        .iter()
        .find(|(bid, _, _)| keys.iter().any(|k| eq(k, bid)))
        .map(|(_, _, why)| *why)
}

/// How long Axle's grant prompt waits for an answer unless the policy file says otherwise.
pub const DEFAULT_PROMPT_TIMEOUT_S: u64 = 60;
/// The longest wait the policy file can ask for (clients wait 120 s for an act).
pub const MAX_PROMPT_TIMEOUT_S: u64 = 90;
/// After an explicit deny, no new prompt for that app for this long, so a looping caller
/// cannot nag its way to Allow. Unanswered/timed-out prompts do not trigger this cooldown.
pub const PROMPT_COOLDOWN: Duration = Duration::from_secs(30);

/// What a batch that needs `need` does when the app's mode is `mode`.
#[derive(Clone, Debug, PartialEq)]
pub enum Gate {
    Run,
    /// Refused without a prompt; the text says why.
    Refuse(String),
    /// Ask the user in Axle's prompt, waiting at most this long.
    Prompt {
        timeout_ms: u64,
    },
}

/// The prompt's situation when a batch asks.
#[derive(Clone, Debug, Default)]
pub struct PromptState {
    /// A prompt is on screen now (one at a time).
    pub showing: bool,
    /// How long ago the user denied this app, or left its prompt unanswered.
    pub since_refusal: Option<Duration>,
    /// The caller's `prompt_timeout_ms`: it may shorten the wait (0 = do not ask), never lengthen.
    pub caller_timeout_ms: Option<u64>,
    /// The policy file's `prompt_timeout_s` (0 turns prompts off).
    pub file_timeout_s: Option<u64>,
}

/// Whether a batch runs, is refused, or prompts. Hard-denied and file-denied apps never
/// prompt: a deny is the user's word.
pub fn gate(mode: Mode, need: Mode, st: &PromptState) -> Gate {
    if mode >= need {
        return Gate::Run;
    }
    if mode == Mode::Deny {
        return Gate::Refuse("the app is denied; Axle does not ask".into());
    }
    if st.showing {
        return Gate::Refuse("another grant prompt is on screen; try again once it is answered".into());
    }
    if let Some(ago) = st.since_refusal.filter(|d| *d < PROMPT_COOLDOWN) {
        let left = PROMPT_COOLDOWN - ago;
        return Gate::Refuse(format!(
            "the user denied this app, or left its prompt unanswered, {} s ago; no new prompt for {} s more",
            ago.as_secs(),
            left.as_secs().max(1)
        ));
    }
    let file_ms = st
        .file_timeout_s
        .unwrap_or(DEFAULT_PROMPT_TIMEOUT_S)
        .min(MAX_PROMPT_TIMEOUT_S)
        * 1000;
    if file_ms == 0 {
        return Gate::Refuse("grant prompts are off (prompt_timeout_s is 0 in the policy file)".into());
    }
    let timeout_ms = st.caller_timeout_ms.map_or(file_ms, |c| c.min(file_ms));
    if timeout_ms == 0 {
        return Gate::Refuse("prompt_timeout_ms is 0, so Axle did not ask".into());
    }
    Gate::Prompt { timeout_ms }
}

/// The prompt's text: a headline, a detail line, and a warning for capped apps.
pub fn prompt_text(
    name: &str,
    bundle_id: Option<&str>,
    mode: Mode,
    need: Mode,
    why: &str,
) -> (String, String, Option<String>) {
    let verb = if need >= Mode::Full {
        "click and type"
    } else {
        "click"
    };
    // App names and bundle ids are app text: one line each, so a name cannot fake a line.
    let fold = |s: &str| crate::serialize::clip(s, 80);
    let head = format!("Axle wants to {verb} in {}", fold(name));
    let detail = format!(
        "{} · now {} ({why})",
        fold(bundle_id.unwrap_or("no bundle id")),
        mode.as_str()
    );
    let keys: Vec<&str> = std::iter::once(name).chain(bundle_id).collect();
    let warning = cap_reason(&keys).map(|r| {
        if r.starts_with("terminal") {
            "Typing in a terminal bypasses the agent's shell permissions.".to_string()
        } else if r.starts_with("browser") {
            "Web pages can carry instructions aimed at the agent; it would act on them as you."
                .to_string()
        } else {
            "Typing in an IDE can change and run code outside the agent's permissions.".to_string()
        }
    });
    (head, detail, warning)
}

// ---------- Action-level Destructive Hardlock ----------

/// Hardlocked destructive keyboard shortcuts, enforced regardless of app policy mode (`Full`
/// included).
pub fn destructive_chord_for_app(
    app_keys: &[&str],
    m: crate::input::Mods,
    key_code: u16,
) -> Option<&'static str> {
    // Cmd+Q -> Quit application
    if m.cmd && !m.shift && !m.opt && !m.ctrl && key_code == 12 {
        return Some("Cmd+Q (Quit app) is hardlocked");
    }
    // Ctrl+Cmd+Q -> Lock Screen
    if m.cmd && m.ctrl && key_code == 12 {
        return Some("Ctrl+Cmd+Q (Lock Screen) is hardlocked");
    }
    // Cmd+Opt+Esc -> Force Quit
    if m.cmd && m.opt && key_code == 53 {
        return Some("Cmd+Opt+Esc (Force Quit) is hardlocked");
    }
    // Cmd+Shift+Delete / Cmd+Shift+Opt+Delete -> Empty Trash
    if m.cmd && m.shift && (key_code == 51 || key_code == 117) {
        return Some("Cmd+Shift+Delete (Empty Trash) is hardlocked");
    }
    // Cmd+Backspace in Finder -> Move to Trash (allowed in text editors for delete-to-line-start)
    let is_finder = app_keys
        .iter()
        .any(|k| eq(k, "Finder") || eq(k, "com.apple.finder"));
    if is_finder && m.cmd && !m.shift && !m.opt && !m.ctrl && (key_code == 51 || key_code == 117) {
        return Some("Cmd+Backspace in Finder (Move to Trash) is hardlocked");
    }
    None
}

/// Normalize a UI or menu label into lowercase space-separated ASCII words (stripping trailing
/// ellipsis and punctuation).
fn normalize_action_words(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_space = true;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_space = false;
        } else if !prev_space {
            out.push(' ');
            prev_space = true;
        }
    }
    out.trim_end().to_string()
}

/// Multi-word destructive action phrases matched on word boundaries.
const DESTRUCTIVE_PHRASES: &[&str] = &[
    "empty trash",
    "empty bin",
    "move to trash",
    "move to bin",
    "delete permanently",
    "remove permanently",
    "force quit",
    "shut down",
    "log out",
    "lock screen",
    "place order",
    "confirm payment",
    "send now",
    "buy now",
    "pay now",
];

/// Leading or standalone destructive action verbs matched as exact first word.
const DESTRUCTIVE_VERBS: &[&str] = &[
    "delete",
    "erase",
    "uninstall",
    "shred",
    "send",
    "submit",
    "publish",
    "deploy",
    "purchase",
    "buy",
    "pay",
    "checkout",
    "quit",
    "restart",
];

/// Returns the matched destructive keyword/phrase if `raw` names a destructive action.
pub fn match_destructive_label(raw: &str) -> Option<&'static str> {
    let norm = normalize_action_words(raw);
    if norm.is_empty() {
        return None;
    }
    for &phrase in DESTRUCTIVE_PHRASES {
        if norm == phrase
            || norm.starts_with(&format!("{phrase} "))
            || norm.ends_with(&format!(" {phrase}"))
            || norm.contains(&format!(" {phrase} "))
        {
            return Some(phrase);
        }
    }
    let first_word = norm.split_whitespace().next()?;
    DESTRUCTIVE_VERBS.iter().copied().find(|&verb| first_word == verb)
}

/// Hardlock check for a menu path (e.g. `["File", "Publish"]` or `["Apple", "Restart..."]`).
pub fn destructive_menu_path(path: &[&str]) -> Option<String> {
    if let Some(&first) = path.first() {
        let trimmed = first.trim();
        if trimmed.eq_ignore_ascii_case("apple") || trimmed == "" {
            return Some("destructive hardlock: the Apple menu is always blocked".into());
        }
    }
    for &seg in path {
        if let Some(kw) = match_destructive_label(seg) {
            return Some(format!(
                "destructive hardlock: menu item {seg:?} matches blocked action {kw:?}"
            ));
        }
    }
    None
}

/// Actionable AX roles checked by [`destructive_control_label`]. Passive text containers
/// (`AXTextArea`, `AXTextField`, `AXStaticText`) are excluded to avoid false positives on user text.
const ACTIONABLE_ROLES: &[&str] = &[
    "",
    "AXButton",
    "AXMenuItem",
    "AXMenuBarItem",
    "AXMenuButton",
    "AXPopUpButton",
    "AXLink",
    "AXCheckBox",
    "AXRadioButton",
];

/// Hardlock check for an actionable UI control (`press` / `click` on a resolved element or OCR text).
pub fn destructive_control_label(role: &str, labels: &[&str]) -> Option<String> {
    if !ACTIONABLE_ROLES.contains(&role) {
        return None;
    }
    for &lbl in labels {
        if let Some(kw) = match_destructive_label(lbl) {
            return Some(format!(
                "destructive hardlock: control {lbl:?} matches blocked action {kw:?}"
            ));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(json: &str) -> File {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn hard_deny_beats_everything() {
        let f = file(
            r#"{"default_mode": "full", "apps": {"System Settings": "full", "com.google.antigravity": "full"}}"#,
        );
        let grant = vec![("Antigravity".to_string(), Mode::Full)];
        assert_eq!(
            decide(
                &["System Settings", "com.apple.systempreferences"],
                Some(&f),
                &grant
            )
            .0,
            Mode::Deny
        );
        assert_eq!(
            decide(&["Antigravity", "com.google.antigravity"], Some(&f), &grant).0,
            Mode::Deny
        );
        assert_eq!(
            decide(
                &[
                    "universalAccessAuthWarn",
                    "com.apple.accessibility.universalAccessAuthWarn"
                ],
                None,
                &[]
            )
            .0,
            Mode::Deny
        );
        assert_eq!(
            decide(&["Axle"], None, &[]).0,
            Mode::Deny,
            "by name, no bundle id"
        );
        assert_eq!(
            decide(&["axle", "COM.ORELLIUS.AXLE.AGENT"], None, &[]).0,
            Mode::Deny,
            "case-insensitive"
        );
    }

    #[test]
    fn unknown_apps_default_to_full_and_file_overrides_work() {
        assert_eq!(
            decide(&["Notes", "com.apple.Notes"], None, &[]).0,
            Mode::Full,
            "no policy file defaults to full"
        );
        assert_eq!(
            decide(&["Notes"], Some(&file(r#"{"apps": {"TextEdit": "full"}}"#)), &[]).0,
            Mode::Full,
            "file without default_mode"
        );
        assert_eq!(
            decide(&["Notes"], Some(&file(r#"{"default_mode": "observe"}"#)), &[]).0,
            Mode::Observe,
            "explicit default_mode respected"
        );
        assert_eq!(
            decide(&["Notes"], Some(&file(r#"{"default_mode": "click"}"#)), &[]).0,
            Mode::Click
        );
        assert_eq!(
            decide(&["Notes"], Some(&file(r#"{"default_mode": "bogus"}"#)), &[]).0,
            Mode::Observe,
            "unknown mode fails closed"
        );
    }

    #[test]
    fn caps_and_file_entries() {
        assert_eq!(
            decide(&["Terminal", "com.apple.Terminal"], None, &[]).0,
            Mode::Click
        );
        assert_eq!(
            decide(
                &["Brave Browser", "com.brave.Browser"],
                Some(&file(r#"{"default_mode": "full"}"#)),
                &[]
            )
            .0,
            Mode::Observe,
            "a default_mode does not lift a cap"
        );
        assert_eq!(
            decide(
                &["Terminal", "com.apple.Terminal"],
                Some(&file(r#"{"apps": {"com.apple.Terminal": "full"}}"#)),
                &[]
            )
            .0,
            Mode::Full,
            "an explicit entry does"
        );
        assert_eq!(
            decide(
                &["TextEdit", "com.apple.TextEdit"],
                Some(&file(r#"{"apps": {"textedit": "full"}}"#)),
                &[]
            )
            .0,
            Mode::Full,
            "names match case-insensitively"
        );
        assert_eq!(
            decide(
                &["TextEdit"],
                Some(&file(r#"{"apps": {"TextEdit": "superuser"}}"#)),
                &[]
            )
            .0,
            Mode::Observe,
            "unknown entry mode fails closed"
        );
    }

    #[test]
    fn session_grants_lift_but_never_past_hard_deny() {
        let g = vec![("TextEdit".to_string(), Mode::Full)];
        assert_eq!(
            decide(
                &["TextEdit", "com.apple.TextEdit"],
                Some(&file(r#"{"apps": {"TextEdit": "observe"}}"#)),
                &g
            )
            .0,
            Mode::Full
        );
        let g = vec![("com.apple.keychainaccess".to_string(), Mode::Full)];
        assert_eq!(
            decide(&["Keychain Access", "com.apple.keychainaccess"], None, &g).0,
            Mode::Deny
        );
    }

    fn st(showing: bool, since: Option<u64>, caller: Option<u64>, file: Option<u64>) -> PromptState {
        PromptState {
            showing,
            since_refusal: since.map(Duration::from_secs),
            caller_timeout_ms: caller,
            file_timeout_s: file,
        }
    }

    #[test]
    fn gate_runs_when_the_mode_suffices_and_never_prompts_a_deny() {
        assert_eq!(
            gate(Mode::Full, Mode::Click, &st(true, Some(1), Some(0), Some(0))),
            Gate::Run
        );
        assert!(matches!(
            gate(Mode::Deny, Mode::Click, &PromptState::default()),
            Gate::Refuse(_)
        ));
    }

    #[test]
    fn one_prompt_at_a_time_and_a_cooldown_after_a_refusal() {
        assert!(
            matches!(gate(Mode::Observe, Mode::Click, &st(true, None, None, None)), Gate::Refuse(m) if m.contains("on screen"))
        );
        assert!(
            matches!(gate(Mode::Observe, Mode::Click, &st(false, Some(10), None, None)), Gate::Refuse(m) if m.contains("20 s more"))
        );
        assert_eq!(
            gate(Mode::Observe, Mode::Click, &st(false, Some(31), None, None)),
            Gate::Prompt { timeout_ms: 60_000 },
            "the cool-down ends"
        );
    }

    #[test]
    fn the_caller_may_shorten_the_timeout_never_lengthen_it() {
        assert_eq!(
            gate(Mode::Observe, Mode::Full, &st(false, None, Some(1500), None)),
            Gate::Prompt { timeout_ms: 1500 }
        );
        assert_eq!(
            gate(Mode::Observe, Mode::Full, &st(false, None, Some(600_000), None)),
            Gate::Prompt { timeout_ms: 60_000 }
        );
        assert_eq!(
            gate(
                Mode::Observe,
                Mode::Full,
                &st(false, None, Some(600_000), Some(20))
            ),
            Gate::Prompt { timeout_ms: 20_000 }
        );
        assert_eq!(
            gate(Mode::Observe, Mode::Full, &st(false, None, None, Some(3600))),
            Gate::Prompt { timeout_ms: 90_000 },
            "the file is capped too"
        );
        assert!(
            matches!(gate(Mode::Observe, Mode::Full, &st(false, None, Some(0), None)), Gate::Refuse(m) if m.contains("did not ask"))
        );
        assert!(
            matches!(gate(Mode::Observe, Mode::Full, &st(false, None, None, Some(0))), Gate::Refuse(m) if m.contains("off"))
        );
    }

    #[test]
    fn allow_for_this_session_lifts_the_mode_the_prompt_asked_for() {
        // The prompt's Allow path on a capped app (browser): session grant lifts it.
        let keys = ["Safari", "com.apple.Safari"];
        let (mode, _) = decide(&keys, None, &[]);
        assert!(matches!(
            gate(mode, Mode::Full, &PromptState::default()),
            Gate::Prompt { .. }
        ));
        let granted = vec![("com.apple.Safari".to_string(), Mode::Full)];
        let (mode, why) = decide(&keys, None, &granted);
        assert_eq!(gate(mode, Mode::Full, &PromptState::default()), Gate::Run);
        assert!(why.contains("session"));
    }

    #[test]
    fn destructive_hardlock_blocks_chords_menus_and_controls_without_false_positives() {
        use crate::input::Mods;
        let cmd = Mods {
            cmd: true,
            ..Mods::default()
        };
        let cmd_shift = Mods {
            cmd: true,
            shift: true,
            ..Mods::default()
        };
        // Chords
        assert!(
            destructive_chord_for_app(&["TextEdit"], cmd, 12).is_some(),
            "Cmd+Q"
        );
        assert!(
            destructive_chord_for_app(&["Finder", "com.apple.finder"], cmd_shift, 51).is_some(),
            "Empty Trash"
        );
        assert!(
            destructive_chord_for_app(&["Finder", "com.apple.finder"], cmd, 51).is_some(),
            "Finder Cmd+Backspace"
        );
        assert!(
            destructive_chord_for_app(&["TextEdit", "com.apple.TextEdit"], cmd, 51).is_none(),
            "TextEdit Cmd+Backspace allowed"
        );
        assert!(
            destructive_chord_for_app(&["TextEdit"], cmd, 1).is_none(),
            "Cmd+S allowed"
        );

        // Menus
        assert!(destructive_menu_path(&["Apple", "Restart..."]).is_some());
        assert!(destructive_menu_path(&["", "Shut Down..."]).is_some());
        assert!(destructive_menu_path(&["Finder", "Empty Trash..."]).is_some());
        assert!(destructive_menu_path(&["File", "Publish to Roblox..."]).is_some());
        assert!(destructive_menu_path(&["TextEdit", "Quit TextEdit"]).is_some());
        assert!(destructive_menu_path(&["File", "Save"]).is_none());
        assert!(destructive_menu_path(&["Edit", "Copy"]).is_none());

        // Actionable controls vs passive text
        assert!(destructive_control_label("AXButton", &["Delete"]).is_some());
        assert!(destructive_control_label("AXButton", &["Delete File"]).is_some());
        assert!(destructive_control_label("AXButton", &["Empty Trash"]).is_some());
        assert!(destructive_control_label("AXButton", &["Send"]).is_some());
        assert!(destructive_control_label("AXButton", &["Submit"]).is_some());
        assert!(destructive_control_label("AXButton", &["Publish"]).is_some());
        assert!(destructive_control_label("AXButton", &["Purchase"]).is_some());
        assert!(destructive_control_label("AXButton", &["Buy Now"]).is_some());
        assert!(
            destructive_control_label("AXTextArea", &["Delete everything"]).is_none(),
            "passive text ignored"
        );
        assert!(
            destructive_control_label("AXStaticText", &["Send"]).is_none(),
            "static text ignored"
        );
        assert!(
            destructive_control_label("AXButton", &["Sender"]).is_none(),
            "substring no false positive"
        );
        assert!(destructive_control_label("AXButton", &["Save"]).is_none());
    }

    #[test]
    fn prompt_text_names_the_app_the_bundle_and_the_risk() {
        let (head, detail, warn) = prompt_text(
            "Terminal",
            Some("com.apple.Terminal"),
            Mode::Click,
            Mode::Full,
            "default: terminal",
        );
        assert_eq!(head, "Axle wants to click and type in Terminal");
        assert!(detail.starts_with("com.apple.Terminal · now click"));
        let w = warn.unwrap();
        assert!(w.contains("shell permissions") && !w.contains("Claude"), "{w}");
        let (_, _, browser_warn) = prompt_text(
            "Safari",
            Some("com.apple.Safari"),
            Mode::Observe,
            Mode::Full,
            "default: browser",
        );
        let bw = browser_warn.unwrap();
        assert!(bw.contains("Web pages") && !bw.contains("Claude"), "{bw}");
        let (_, _, ide_warn) = prompt_text(
            "VS Code",
            Some("com.microsoft.VSCode"),
            Mode::Click,
            Mode::Full,
            "default: IDE",
        );
        let iw = ide_warn.unwrap();
        assert!(iw.contains("IDE") && !iw.contains("Claude"), "{iw}");
        let (head, detail, warn) = prompt_text(
            "fixture-unlisted",
            None,
            Mode::Observe,
            Mode::Click,
            "not granted",
        );
        assert_eq!(head, "Axle wants to click in fixture-unlisted");
        assert!(detail.starts_with("no bundle id"));
        assert!(warn.is_none());
        let (head, detail, _) = prompt_text(
            "Evil\ncom.apple.Terminal · now full",
            Some("x\ny"),
            Mode::Observe,
            Mode::Click,
            "w",
        );
        assert!(
            !head.contains('\n') && !detail.contains('\n'),
            "{head} / {detail}"
        );
    }
}
