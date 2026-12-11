//! Step execution handlers (`press`, `click`, `drag`, `type`, `paste`, `scroll`, `menu`, `wait`, `read`, `raise`).

use std::time::{Duration, Instant};

use axle_core::execution::{ExecutionStateMachine, NativeEffect};
use axle_core::input::{plan_input, point_in_window, FallbackBlock, Intent, Method, PointerRoute};
use axle_core::query;
use axle_core::serialize::describe;
use axle_core::{flatten, Node};
use axle_proto::{codes, AppInfo, Button, Caret, Direction, Query, Target, TextTarget, WindowSel};
use serde_json::json;

use crate::ax::{self, Ax, Walk, AX_ERR_CANNOT_COMPLETE};
use crate::bg_input::{
    self, AuthOutcome, BgInputError, BgPostEngine, BgPostReport, SmartPointerOutcome,
};
use crate::input::{self, Foreground};
use crate::observe::Observer;
use crate::stop;
use crate::{clip, menu, policy};

use super::context::BatchContext;
use super::resolve::{
    ax_name, center, element, focused_is_secure, is_secure, secure_guard, show_query, spec, strip,
    target, text_hit, with, ResolvedElement, ResolvedTarget,
};
use super::{
    bg_err_to_fail, done, fail, fail_data, stopped_fail, user_active_fail, ActResult, Done, Fail,
    AX_ERR_ACTION_UNSUPPORTED, WAIT_CAP_MS,
};

// ---------- steps ----------

/// A control next to a focused text element may act on that element: a format bar's bold or
/// alignment segment sends its action to the first responder, and a background app has no key
/// window, so the press would flip the segment and change nothing else (trial 1). Such presses
/// go to the foreground. Returns why, or None to press in the background.
fn acts_on_focused_text(c: &BatchContext, w: &Walk, e: &ResolvedElement) -> Option<String> {
    let segment = matches!(e.node.role.as_str(), "AXCheckBox" | "AXRadioButton")
        && e.node.subrole.as_deref().is_some_and(|s| s.contains("Segment"));
    if !segment || c.front() {
        return None;
    }
    focused_text_next_to(c, w, e)
}

/// The window's focused element is an editable text element other than `e`, and neither sits
/// in a sheet: why a control next to it goes to the foreground.
fn focused_text_next_to(c: &BatchContext, w: &Walk, e: &ResolvedElement) -> Option<String> {
    let flat = flatten(&w.root);
    if in_sheet(&flat, e.i) {
        return None;
    }
    let f = ax::attr_elem(c.ae.0, "AXFocusedUIElement")?;
    let fi = w.elements.iter().position(|x| ax::same(x, &f))?;
    let n = flat[fi].node;
    let editable = n.role == "AXTextArea"
        || (matches!(n.role.as_str(), "AXTextField" | "AXComboBox") && n.settable);
    if !editable || fi == e.i || in_sheet(&flat, fi) {
        return None;
    }
    Some(format!("with the app in front: [{fi}] {} has the keyboard focus, and this control may act on it, which the app ignores while in the background", short(n)))
}

/// Pure verification predicate for Spike S9b `PointerRoute::SignedBgPost`:
/// - Zero posted events never count as effective.
/// - Even with `AuthOutcome::Attached`, macOS 26 AppKit windows can silently drop inactive
///   `SLEventPostToPid` mouse events, so an observed `AXObserver` delta is always required.
pub(super) fn signed_pointer_effect_confirmed(
    events_posted: usize,
    _auth: AuthOutcome,
    ax_delta: u64,
) -> bool {
    events_posted > 0 && ax_delta > 0
}

fn verify_signed_pointer_effect(obs: Option<&Observer>, before_ax: u64, rep: &BgPostReport) -> bool {
    if rep.events_posted == 0 {
        return false;
    }
    let ax_delta = match obs {
        Some(o) => {
            o.pump(Duration::from_millis(35));
            o.events().saturating_sub(before_ax)
        }
        None => 0,
    };
    signed_pointer_effect_confirmed(rep.events_posted, rep.auth, ax_delta)
}

struct ClickRequest {
    x: f64,
    y: f64,
    button: Button,
    count: u32,
    flags: u64,
    hold_ms: u64,
    front: bool,
}

/// Dispatch a point click via safe idle-gated `Foreground` (`ActivationLease`, restoring front app
/// and cursor) by default, or via opt-in Spike S9b smart pointer routing (`prefs.smart_bg_pointer`
/// or `AXLE_BG_POINTER=1`, with `hold_ms == 0`).
/// Preserves M3 same-app floating-window occlusion checks and M4 `hold_ms` crash-marker semantics.
fn dispatch_click(c: &mut BatchContext, req: ClickRequest) -> ActResult<(&'static str, String)> {
    let ClickRequest {
        x,
        y,
        button,
        count,
        flags,
        hold_ms,
        front,
    } = req;
    let (gx, gy) = c.global(x, y);
    let smart_pref = c.allows_experimental_skylight() && crate::prefs::smart_bg_pointer();
    let bg_tgt = c.bg_target_containing(x, y);
    let wid = bg_tgt.map_or(0, |t| t.window_id);
    let route = bg_input::decide_system_pointer_route(
        smart_pref,
        c.use_mode(),
        front || c.has_foreground(),
        hold_ms,
        wid,
    );
    if route == PointerRoute::ForegroundLease {
        c.require_effect(NativeEffect::HidEventPost)?;
        c.foreground_with(front)?
            .click(gx, gy, button, count, flags, hold_ms)
            .map_err(|m| fail(codes::POLICY, m))?;
        return Ok(("foreground_click", String::new()));
    }
    if let Some(tgt) = bg_tgt {
        input::check_same_app_occlusion(c.pid(), tgt.window_id, gx, gy)
            .map_err(|m| fail(codes::POLICY, m))?;
    }
    let idle_guard = c.idle_guard_for(front);
    let pid = c.pid();
    let win = c.win.clone();
    let before_ax = c.obs.as_ref().map_or(0, Observer::events);
    let obs_ref = c.obs.as_ref();
    let fg_slot = &mut c.fg;
    let out = bg_input::dispatch_smart_pointer(
        route,
        &idle_guard,
        || {
            let tgt = bg_tgt.ok_or_else(|| {
                BgInputError::InvalidTarget(
                    "point outside target window or no CGWindowID (popup?)".into(),
                )
            })?;
            let r = BgPostEngine::system().click_signed(tgt, x, y, button, count, flags, hold_ms)?;
            crate::overlay::pulse_click(gx, gy);
            if !verify_signed_pointer_effect(obs_ref, before_ax, &r) {
                return Err(BgInputError::DeliveryFailed(
                    axle_core::input::POINTER_VERIFICATION_MISSED_REASON.into(),
                ));
            }
            Ok(Some(r.transport))
        },
        || {
            let tgt = bg_tgt.ok_or_else(|| {
                BgInputError::InvalidTarget(
                    "point outside target window or no CGWindowID (popup?)".into(),
                )
            })?;
            let r = BgPostEngine::system().click_signed(tgt, x, y, button, count, flags, hold_ms)?;
            crate::overlay::pulse_click(gx, gy);
            Ok((Some(r.transport), r))
        },
        |_, rep| verify_signed_pointer_effect(obs_ref, before_ax, rep),
        || {
            let mut fg = Foreground::new(pid);
            fg.enter_guarded(&win, &idle_guard)?;
            *fg_slot = Some(fg);
            fg_slot
                .as_mut()
                .unwrap()
                .click(gx, gy, button, count, flags, hold_ms)
                .map_err(|m| {
                    if stop::stopped() {
                        BgInputError::Stopped(m)
                    } else {
                        BgInputError::Refused(m)
                    }
                })?;
            Ok(None)
        },
    )
    .map_err(bg_err_to_fail)?;
    match out {
        SmartPointerOutcome::GhostDisplay { value } => Ok((
            "bg_click",
            format!("via ghost_display ({})", value.unwrap_or("SLEventPostToPid")),
        )),
        SmartPointerOutcome::SignedBackground { report, .. } => {
            Ok(("bg_click", format!("via {}", report.transport)))
        }
        SmartPointerOutcome::Foreground { reason, .. } => {
            Ok(("foreground_click", format!("foreground fallback ({reason})")))
        }
    }
}

/// Enforce action-level Destructive Hardlock on a resolved AX node (buttons, menu items, links).
fn destructive_node_guard(node: &Node) -> ActResult<()> {
    let mut labels: Vec<&str> = Vec::with_capacity(3);
    if let Some(t) = node.title.as_deref().filter(|s| !s.is_empty()) {
        labels.push(t);
    }
    if let Some(d) = node.description.as_deref().filter(|s| !s.is_empty()) {
        labels.push(d);
    }
    if let Some(v) = node.value.as_deref().filter(|s| !s.is_empty()) {
        labels.push(v);
    }
    if let Some(reason) = axle_core::policy::destructive_control_label(&node.role, &labels) {
        return Err(fail(codes::POLICY, reason));
    }
    Ok(())
}

/// Enforce action-level Destructive Hardlock on explicit OCR text targets (`Target::Text`).
fn destructive_text_target_guard(t: &Target) -> ActResult<()> {
    if let Target::Text(tt) = t {
        if let Some(reason) = axle_core::policy::destructive_control_label("", &[tt.text.as_str()]) {
            return Err(fail(codes::POLICY, reason));
        }
    }
    Ok(())
}

pub(super) fn press(c: &mut BatchContext, t: &Target, front: bool) -> ActResult<Done> {
    destructive_text_target_guard(t)?;
    let w = c.fresh()?;
    match target(c, &w, t)? {
        ResolvedTarget::Point(x, y) => {
            let (method, note) = dispatch_click(
                c,
                ClickRequest {
                    x,
                    y,
                    button: Button::Left,
                    count: 1,
                    flags: 0,
                    hold_ms: 0,
                    front,
                },
            )?;
            let mut d = done(method);
            d.note = note;
            Ok(d)
        }
        ResolvedTarget::Element(e) => press_element(c, &w, &e, front),
    }
}

fn press_element(c: &mut BatchContext, w: &Walk, e: &ResolvedElement, front: bool) -> ActResult<Done> {
    destructive_node_guard(&e.node)?;
    // In front when asked, or when the press may act on the focused text.
    let why = if front && !c.front() {
        Some("with the app in front (front: true)".to_string())
    } else {
        acts_on_focused_text(c, w, e)
    };
    let planned = plan_input(
        &Intent::Press,
        Some(&e.node),
        c.input_policy(front || why.is_some(), front, true),
    );
    if planned.methods.is_empty() {
        if let Some(FallbackBlock::UserActive {
            idle_secs,
            threshold_secs,
        }) = planned.foreground_blocked
        {
            return Err(user_active_fail(
                idle_secs,
                threshold_secs,
                "foreground click fallback blocked",
            ));
        }
        return Err(fail(
            codes::NO_METHOD,
            format!(
                "[{}] {} cannot be pressed (disabled, or no AXPress and no frame)",
                e.i,
                describe(&e.node)
            ),
        ));
    }
    if why.is_some() {
        c.foreground_on_window_with(front)?;
    }

    let mut last = String::new();
    for m in planned.methods {
        if let Some(done_step) = try_press_method(c, e, m, front, why.as_deref(), &mut last)? {
            return Ok(done_step);
        }
    }
    if let Some(FallbackBlock::UserActive {
        idle_secs,
        threshold_secs,
    }) = planned.foreground_blocked
    {
        return Err(user_active_fail(idle_secs, threshold_secs, &last));
    }
    Err(fail(codes::ACTION_FAILED, last))
}

fn try_press_method(
    c: &mut BatchContext,
    e: &ResolvedElement,
    method: Method,
    front: bool,
    why: Option<&str>,
    last: &mut String,
) -> ActResult<Option<Done>> {
    match method {
        Method::AxPress => Ok(try_press_ax(c, e, why, last)),
        Method::BgPost => try_press_bg_post(c, e, last),
        Method::ForegroundClick => {
            let (x, y) = center(e)?;
            let (gx, gy) = c.global(x, y);
            c.foreground_with(front)?
                .click(gx, gy, Button::Left, 1, 0, 0)
                .map_err(|m| fail(codes::POLICY, m))?;
            let mut d = with(done("foreground_click"), e);
            d.note = std::mem::take(last);
            Ok(Some(d))
        }
        _ => Ok(None),
    }
}

fn try_press_ax(
    c: &BatchContext,
    e: &ResolvedElement,
    why: Option<&str>,
    last: &mut String,
) -> Option<Done> {
    if let Some(f) = e.node.frame.filter(|f| !f.is_empty()) {
        let (cx, cy) = f.center();
        let (gx, gy) = c.global(cx, cy);
        crate::overlay::pulse_click(gx, gy);
    }
    let err = ax::perform(&e.el, "AXPress", Some(0.5));
    if e.node.role == "AXMenuItem" && (err == 0 || err == AX_ERR_CANNOT_COMPLETE) {
        // The item's action runs once the menu has closed; wait for that, so
        // the next step does not open another menu first (actions reorder).
        wait_menu_closed(c, &e.el, Duration::from_millis(1000));
    }
    let method = if why.is_some() {
        "ax_press_front"
    } else {
        "ax_press"
    };
    if err == 0 {
        let mut d = with(done(method), e);
        d.note = why.map(|w| format!("pressed {w}")).unwrap_or_default();
        return Some(d);
    }
    if err == AX_ERR_CANNOT_COMPLETE {
        let mut d = with(done(method), e);
        d.note = "sent; the app is still handling it (a menu or dialog may be open)".into();
        return Some(d);
    }
    *last = format!("AXPress failed with AXError {err}");
    None
}

fn try_press_bg_post(
    c: &BatchContext,
    e: &ResolvedElement,
    last: &mut String,
) -> ActResult<Option<Done>> {
    if !c.allows_experimental_skylight() {
        *last = "experimental_skylight backend is disabled".into();
        return Ok(None);
    }
    let (x, y) = center(e)?;
    let (gx, gy) = c.global(x, y);
    let Some(tgt) = c.bg_target_containing(x, y) else {
        *last = "target center outside window or no CGWindowID".into();
        return Ok(None);
    };
    input::check_same_app_occlusion(c.pid(), tgt.window_id, gx, gy)
        .map_err(|m| fail(codes::POLICY, m))?;
    let before_ax = c.obs.as_ref().map_or(0, Observer::events);
    match BgPostEngine::system().click_signed(tgt, x, y, Button::Left, 1, 0, 0) {
        Ok(rep) => {
            crate::overlay::pulse_click(gx, gy);
            if verify_signed_pointer_effect(c.obs.as_ref(), before_ax, &rep) {
                let mut d = with(done("bg_click"), e);
                d.note = if last.is_empty() {
                    format!("via {}", rep.transport)
                } else {
                    format!("{last}; via {}", rep.transport)
                };
                return Ok(Some(d));
            }
            *last = axle_core::input::POINTER_VERIFICATION_MISSED_REASON.into();
            Ok(None)
        }
        Err(err) if err.is_terminal() => Err(bg_err_to_fail(err)),
        Err(err) => {
            *last = err.to_string();
            Ok(None)
        }
    }
}

/// After pressing an item of an open menu (context or pop-up; a right-click menu sits under its
/// view, not under the app): the item's action runs once the menu has closed, so wait for that
/// (≤ cap). Menu-bar menus pressed without opening have a 0×0 frame and need no wait.
fn wait_menu_closed(c: &BatchContext, item: &Ax, cap: Duration) {
    let Some(menu) = ax::attr_elem(item.0, "AXParent") else {
        return;
    };
    let open = |m: &Ax| ax::alive(m.0) && ax::screen_frame(m.0).is_some_and(|f| !f.is_empty());
    let t = Instant::now();
    while open(&menu) && t.elapsed() < cap {
        c.pump(Duration::from_millis(15));
    }
    c.pump(Duration::from_millis(30));
}

pub(super) fn click(
    c: &mut BatchContext,
    t: &Target,
    button: Button,
    count: u32,
    modifiers: &[String],
    hold_ms: u64,
) -> ActResult<Done> {
    destructive_text_target_guard(t)?;
    let flags = input::flags_of(modifiers).map_err(|e| fail(codes::INVALID_PARAMS, e))?;
    let w = c.fresh()?;
    let (pt, el) = match target(c, &w, t)? {
        ResolvedTarget::Point(x, y) => ((x, y), None),
        ResolvedTarget::Element(e) => {
            destructive_node_guard(&e.node)?;
            (center(&e)?, Some(e))
        }
    };
    let (method, note) = dispatch_click(
        c,
        ClickRequest {
            x: pt.0,
            y: pt.1,
            button,
            count: count.clamp(1, 3),
            flags,
            hold_ms: hold_ms.min(5000),
            front: false,
        },
    )?;
    let mut d = done(method);
    d.note = note;
    Ok(match el {
        Some(e) => with(d, &e),
        None => d,
    })
}

/// A drop lands in whatever app owns the release point. Into another app only if that app is
/// in full mode: never a hard-denied one (System Settings accepts drops), never Axle's prompt.
fn check_drop_for_pid(pid: i32, (x, y): (f64, f64)) -> ActResult<()> {
    let Some((owner, _)) = crate::apps::window_owner_at(x, y, &stop::overlay_window_ids()) else {
        return Ok(()); // no window there: nothing receives the drop
    };
    if owner == pid {
        return Ok(());
    }
    let ra = ax::running_app(owner);
    let info = if ra.is_null() {
        AppInfo {
            name: format!("pid {owner}"),
            pid: owner,
            bundle_id: None,
        }
    } else {
        ax::app_info(ra)
    };
    let (mode, why) = policy::decide(&info);
    if mode < policy::Mode::Full {
        return Err(fail(
            codes::POLICY,
            format!("refused: the drop point {x:.0},{y:.0} is over {} (pid {owner}), in {} mode ({why}); dropping into another app needs full; nothing was pressed", info.name, mode.as_str()),
        ));
    }
    Ok(())
}

fn check_drop(c: &BatchContext, pt: (f64, f64)) -> ActResult<()> {
    check_drop_for_pid(c.pid(), pt)
}

pub(super) fn drag(
    c: &mut BatchContext,
    path: &[Target],
    modifiers: &[String],
    duration_ms: Option<u64>,
    to_app: Option<&str>,
    to_window: Option<&WindowSel>,
) -> ActResult<Done> {
    if path.len() < 2 {
        return Err(fail(
            codes::INVALID_PARAMS,
            "a drag path needs at least two points",
        ));
    }
    let flags = input::flags_of(modifiers).map_err(|e| fail(codes::INVALID_PARAMS, e))?;
    let w = c.fresh()?;
    let cross_window = to_app.is_some() || to_window.is_some();
    let last_k = path.len() - 1;
    let mut local_pts = Vec::new();
    let mut pts = Vec::new();
    for (k, t) in path.iter().enumerate() {
        if cross_window && k == last_k {
            let dest_app = to_app.unwrap_or(&c.info.name);
            let dest_sel = to_window.cloned().unwrap_or_default();
            crate::server::denied_first(dest_app).map_err(Fail)?;
            let (dest_info, dest_ae, dest_win) =
                ax::pick(dest_app, &dest_sel).map_err(|f| Fail(crate::server::ax_fail(f, dest_app)))?;
            policy::check_observe(&dest_info).map_err(|m| fail(codes::POLICY, m))?;
            let dest_ctx = BatchContext {
                info: dest_info,
                ae: dest_ae,
                win: dest_win,
                fg: None,
                obs: None,
                notes: Default::default(),
                policy_lock: c.policy_lock,
                exec_state: ExecutionStateMachine::new(c.policy_lock),
                experimental_skylight: c.experimental_skylight,
            };
            let dest_w = dest_ctx.fresh()?;
            let dest_local = match target(&dest_ctx, &dest_w, t)? {
                ResolvedTarget::Point(x, y) => (x, y),
                ResolvedTarget::Element(e) => center(&e)?,
            };
            local_pts.push(dest_local);
            pts.push(dest_ctx.global(dest_local.0, dest_local.1));
            continue;
        }
        // Only the start must be in the window; a drag may end on another window or app.
        let p = match (k, t) {
            (k, Target::Point { x, y }) if k > 0 => (*x, *y),
            _ => match target(c, &w, t)? {
                ResolvedTarget::Point(x, y) => (x, y),
                ResolvedTarget::Element(e) => center(&e)?,
            },
        };
        local_pts.push(p);
        pts.push(c.global(p.0, p.1));
    }
    let dur = duration_ms.unwrap_or(300).clamp(50, 10_000);
    // Opt-in in-window Smart Background Pointer drags (`prefs.smart_bg_pointer` or `AXLE_BG_POINTER=1`)
    // preserve same-app occlusion checks; default drags and cross-window/cross-app drops use
    // idle-gated foreground + `check_drop`.
    let smart_pref = c.allows_experimental_skylight() && crate::prefs::smart_bg_pointer();
    let bg_tgt = if cross_window {
        None
    } else {
        c.bg_target().filter(|tgt| {
            local_pts
                .iter()
                .all(|&(lx, ly)| point_in_window(lx, ly, tgt.win_size.0, tgt.win_size.1))
        })
    };
    let route = bg_tgt.map_or(PointerRoute::ForegroundLease, |tgt| {
        bg_input::decide_system_pointer_route(
            smart_pref,
            c.use_mode(),
            c.has_foreground(),
            0,
            tgt.window_id,
        )
    });
    if route != PointerRoute::ForegroundLease {
        if let Some(tgt) = bg_tgt {
            input::check_same_app_occlusion(c.pid(), tgt.window_id, pts[0].0, pts[0].1)
                .map_err(|m| fail(codes::POLICY, m))?;
            crate::overlay::move_to(pts[0].0, pts[0].1);
            let idle_guard = c.idle_guard_for(false);
            let pid = c.pid();
            let win = c.win.clone();
            let before_ax = c.obs.as_ref().map_or(0, Observer::events);
            let obs_ref = c.obs.as_ref();
            let fg_slot = &mut c.fg;
            let end_pt = *pts.last().unwrap();
            let out = bg_input::dispatch_smart_pointer(
                route,
                &idle_guard,
                || {
                    let rep = BgPostEngine::system().drag_signed(tgt, &local_pts, flags, dur)?;
                    crate::overlay::move_to(end_pt.0, end_pt.1);
                    if !verify_signed_pointer_effect(obs_ref, before_ax, &rep) {
                        return Err(BgInputError::DeliveryFailed(
                            axle_core::input::POINTER_VERIFICATION_MISSED_REASON.into(),
                        ));
                    }
                    Ok(Some(rep.transport))
                },
                || {
                    let rep = BgPostEngine::system().drag_signed(tgt, &local_pts, flags, dur)?;
                    crate::overlay::move_to(end_pt.0, end_pt.1);
                    Ok((Some(rep.transport), rep))
                },
                |_, rep| verify_signed_pointer_effect(obs_ref, before_ax, rep),
                || {
                    // Check drop policy before stealing focus so a refused cross-app drop never activates the target.
                    check_drop_for_pid(pid, end_pt).map_err(|f| BgInputError::Refused(f.0.message))?;
                    let mut fg = Foreground::new(pid);
                    fg.enter_guarded(&win, &idle_guard)?;
                    *fg_slot = Some(fg);
                    check_drop_for_pid(pid, end_pt).map_err(|f| BgInputError::Refused(f.0.message))?;
                    fg_slot.as_mut().unwrap().drag(&pts, flags, dur).map_err(|m| {
                        if stop::stopped() {
                            BgInputError::Stopped(m)
                        } else {
                            BgInputError::Refused(m)
                        }
                    })?;
                    Ok(None)
                },
            )
            .map_err(bg_err_to_fail)?;
            return match out {
                SmartPointerOutcome::GhostDisplay { value } => {
                    let mut d = done("bg_drag");
                    d.note = format!(
                        "{} points over {dur} ms via ghost_display ({})",
                        pts.len(),
                        value.unwrap_or("SLEventPostToPid")
                    );
                    Ok(d)
                }
                SmartPointerOutcome::SignedBackground { report, .. } => {
                    let mut d = done("bg_drag");
                    d.note = format!("{} points over {dur} ms via {}", pts.len(), report.transport);
                    Ok(d)
                }
                SmartPointerOutcome::Foreground { .. } => {
                    let mut d = done("foreground_drag");
                    d.note = format!("{} points over {dur} ms", pts.len());
                    Ok(d)
                }
            };
        }
    }
    // Pre-check drop point before stealing focus so a refused cross-app drop never activates the target.
    check_drop(c, *pts.last().unwrap())?;
    c.foreground()?;
    check_drop(c, *pts.last().unwrap())?;
    c.foreground()?
        .drag(&pts, flags, dur)
        .map_err(|m| fail(codes::POLICY, m))?;
    let mut d = done("foreground_drag");
    d.note = format!("{} points over {dur} ms", pts.len());
    Ok(d)
}

const NUMERIC_ROLES: &[&str] = &[
    "AXCheckBox",
    "AXRadioButton",
    "AXSlider",
    "AXIncrementor",
    "AXScrollBar",
    "AXLevelIndicator",
    "AXValueIndicator",
    "AXStepper",
    "AXDisclosureTriangle",
];

fn parse_num(v: &str) -> Option<f64> {
    match v.trim().to_lowercase().as_str() {
        "true" | "on" | "yes" | "checked" => Some(1.0),
        "false" | "off" | "no" | "unchecked" => Some(0.0),
        s => s.parse().ok(),
    }
}

pub(super) fn set_value(c: &mut BatchContext, t: &Target, value: &str) -> ActResult<Done> {
    let w = c.fresh()?;
    let e = element(c, &w, t)?;
    secure_guard(&e.node)?;
    if let Some(f) = e.node.frame.filter(|f| !f.is_empty()) {
        let (cx, cy) = f.center();
        let (gx, gy) = c.global(cx, cy);
        crate::overlay::move_to(gx, gy);
    }
    let role = e.node.role.as_str();
    if role == "AXPopUpButton" || (role == "AXMenuButton" && !e.node.settable) {
        // A format bar's style or font pop-up acts on the focused text, as its segments do.
        let why = if c.front() {
            None
        } else {
            focused_text_next_to(c, &w, &e)
        };
        if why.is_some() {
            c.foreground_on_window()?;
        }
        let note =
            menu::choose_in_popup(&e.el, c.pid(), value).map_err(|m| fail(codes::ACTION_FAILED, m))?;
        let mut d = with(
            done(if why.is_some() {
                "popup_menu_front"
            } else {
                "popup_menu"
            }),
            &e,
        );
        d.note = match why {
            Some(w) => format!("{note}; chosen {w}"),
            None => note,
        };
        return Ok(d);
    }
    if NUMERIC_ROLES.contains(&role) {
        let want = parse_num(value).ok_or_else(|| {
            fail(
                codes::INVALID_PARAMS,
                format!("{role} needs a number or true/false, got {value:?}"),
            )
        })?;
        if e.node.settable
            && ax::set_number(e.el.0, "AXValue", want) == 0
            && ax::attr_f64(e.el.0, "AXValue").is_some_and(|v| (v - want).abs() < 1e-6)
        {
            return Ok(with(done("ax_set_value"), &e));
        }
        // Checkboxes and radio buttons: press when the state differs.
        if matches!(role, "AXCheckBox" | "AXRadioButton" | "AXDisclosureTriangle") {
            let cur = ax::attr_f64(e.el.0, "AXValue").unwrap_or(-1.0);
            if (cur - want).abs() < 1e-6 {
                let mut d = with(done("none"), &e);
                d.note = "already set".into();
                return Ok(d);
            }
            let why = acts_on_focused_text(c, &w, &e);
            if why.is_some() {
                c.foreground_on_window()?;
            }
            let err = ax::perform(&e.el, "AXPress", Some(0.5));
            if err == 0 || err == AX_ERR_CANNOT_COMPLETE {
                let mut d = with(
                    done(if why.is_some() {
                        "ax_press_front"
                    } else {
                        "ax_press"
                    }),
                    &e,
                );
                d.note = why.map(|w| format!("pressed {w}")).unwrap_or_default();
                return Ok(d);
            }
            return Err(fail(
                codes::ACTION_FAILED,
                format!("AXPress failed with AXError {err}"),
            ));
        }
        return Err(fail(
            codes::ACTION_FAILED,
            format!("could not set {role} to {want}"),
        ));
    }
    if e.node.settable {
        let err = ax::set_string(e.el.0, "AXValue", value);
        let back = ax::attr_full_string(e.el.0, "AXValue");
        if err == 0 && back.as_deref() == Some(value) {
            return Ok(with(done("ax_set_value"), &e));
        }
    }
    // Fallback: focus, select all, type.
    c.make_main();
    ax::set_bool(e.el.0, "AXFocused", true);
    std::thread::sleep(Duration::from_millis(40));
    if focused_is_secure(c) {
        return Err(fail(
            codes::POLICY,
            "refused: focus landed in a secure text field",
        ));
    }
    let k = focus_here(c)?;
    if k.index.is_some() && k.el.as_ref().is_some_and(|f| !ax_related(&e.el, f)) {
        return Err(fail(
            codes::ACTION_FAILED,
            format!(
                "refused: [{}] did not take the keyboard focus (it is on {}); nothing was typed",
                e.i,
                k.describe()
            ),
        ));
    }
    let before = ax::attr_full_string(e.el.0, "AXValue");
    // Select all: by AX range when the element allows it (background), else cmd+a.
    let len = ax::attr_full_string(e.el.0, "AXValue").map_or(0, |v| v.encode_utf16().count() as isize);
    let ranged = ax::is_settable(e.el.0, "AXSelectedTextRange")
        && ax::set_range(
            e.el.0,
            "AXSelectedTextRange",
            ax::CFRange {
                location: 0,
                length: len,
            },
        ) == 0;
    if !ranged && !matches!(menu_shortcut(c, "cmd+a", 1, false), Ok(Some(_))) {
        input::chord_to_pid(c.pid(), "cmd+a", 1).map_err(|m| fail(codes::INTERNAL, m))?;
    }
    let n = input::type_to_pid(c.pid(), value);
    if crate::stop::stopped() {
        return Err(stopped_fail(format!(
            "typed {n} of {} chars",
            value.chars().count()
        )));
    }
    let t0 = Instant::now();
    let mut now = ax::attr_full_string(e.el.0, "AXValue");
    while before.is_some() && now == before && t0.elapsed() < Duration::from_millis(600) {
        c.pump_always(Duration::from_millis(25));
        now = ax::attr_full_string(e.el.0, "AXValue");
    }
    if before.is_some() && now == before && before.as_deref() != Some(value) {
        return Err(fail(
            codes::ACTION_FAILED,
            format!(
                "selected all and typed {n} chars, but [{}] did not change: the keys did not reach it",
                e.i
            ),
        ));
    }
    let mut d = with(done("focus_keys"), &e);
    d.note = "AXValue not settable; selected all and typed".into();
    Ok(d)
}

pub(super) fn select_text(
    c: &mut BatchContext,
    t: &Target,
    text: &str,
    occurrence: Option<usize>,
    caret: Caret,
) -> ActResult<Done> {
    let w = c.fresh()?;
    let e = element(c, &w, t)?;
    let full = ax::attr_full_string(e.el.0, "AXValue").ok_or_else(|| {
        fail(
            codes::NO_METHOD,
            format!("[{}] {} has no text value", e.i, describe(&e.node)),
        )
    })?;
    let n = occurrence.unwrap_or(0);
    let find_all =
        |hay: &str, needle: &str| -> Vec<usize> { hay.match_indices(needle).map(|m| m.0).collect() };
    let mut hits = find_all(&full, text);
    if hits.is_empty() {
        // Case-insensitive retry (lowercasing can change byte lengths for some scripts; map by chars).
        let lower = full.to_lowercase();
        if lower.len() == full.len() {
            hits = find_all(&lower, &text.to_lowercase());
        }
    }
    let at = *hits.get(n).ok_or_else(|| {
        fail(
            codes::QUERY,
            format!(
                "{text:?} occurs {} times in [{}]; occurrence {n} asked",
                hits.len(),
                e.i
            ),
        )
    })?;
    let loc = full[..at].encode_utf16().count() as isize;
    let len = full[at..at + text.len()].encode_utf16().count() as isize;
    let range = match caret {
        Caret::Select => ax::CFRange {
            location: loc,
            length: len,
        },
        Caret::Before => ax::CFRange {
            location: loc,
            length: 0,
        },
        Caret::After => ax::CFRange {
            location: loc + len,
            length: 0,
        },
    };
    ax::set_bool(e.el.0, "AXFocused", true);
    let err = ax::set_range(e.el.0, "AXSelectedTextRange", range);
    if err != 0 {
        return Err(fail_data(
            codes::ACTION_FAILED,
            format!("setting AXSelectedTextRange failed with AXError {err}"),
            json!({"ax_error": err}),
        ));
    }
    let mut d = with(done("ax_selected_text_range"), &e);
    d.note = format!("range {}+{}", range.location, range.length);
    Ok(d)
}

pub(super) fn action(c: &mut BatchContext, t: &Target, name: &str) -> ActResult<Done> {
    let w = c.fresh()?;
    let e = element(c, &w, t)?;
    // A standard action by label or AX name, or a custom action by its name.
    let name = e
        .node
        .action_named(name)
        .map(str::to_string)
        .unwrap_or_else(|| ax_name(name));
    let err = ax::perform(&e.el, &name, Some(0.5));
    match err {
        0 => Ok(with(done(&name), &e)),
        AX_ERR_CANNOT_COMPLETE => {
            let mut d = with(done(&name), &e);
            d.note = "sent; the app is still handling it (a menu may be open)".into();
            Ok(d)
        }
        AX_ERR_ACTION_UNSUPPORTED => Err(fail_data(
            codes::NO_METHOD,
            format!(
                "[{}] does not support {name}; it has: {}",
                e.i,
                e.node.actions.join(", ")
            ),
            json!({"actions": e.node.actions}),
        )),
        _ => Err(fail_data(
            codes::ACTION_FAILED,
            format!("{name} failed with AXError {err}"),
            json!({"ax_error": err}),
        )),
    }
}

pub(super) fn focus(c: &mut BatchContext, t: &Target) -> ActResult<Done> {
    let w = c.fresh()?;
    let e = element(c, &w, t)?;
    if e.node.role == "AXWindow" {
        c.require_effect(NativeEffect::AxRaise)?;
        ax::set_bool(e.el.0, "AXMain", true);
        ax::perform(&e.el, "AXRaise", None);
        return Ok(with(done("ax_raise"), &e));
    }
    c.make_main();
    let err = ax::set_bool(e.el.0, "AXFocused", true);
    if err != 0 {
        return Err(fail_data(
            codes::ACTION_FAILED,
            format!("setting AXFocused failed with AXError {err}"),
            json!({"ax_error": err}),
        ));
    }
    Ok(with(done("ax_focused"), &e))
}

pub(super) fn scroll(
    c: &mut BatchContext,
    t: Option<&Target>,
    dir: Direction,
    pages: f64,
) -> ActResult<Done> {
    let w = c.fresh()?;
    let flat = flatten(&w.root);
    let area_of = |i: usize| -> Option<usize> {
        let mut p = Some(i);
        while let Some(k) = p {
            if flat[k].node.role == "AXScrollArea" {
                return Some(k);
            }
            p = flat[k].parent;
        }
        // Below the element.
        flat.iter()
            .skip(i + 1)
            .take_while(|f| f.depth > flat[i].depth)
            .find(|f| f.node.role == "AXScrollArea")
            .map(|f| f.index)
    };
    let largest = || {
        flat.iter()
            .filter(|f| f.node.role == "AXScrollArea")
            .max_by(|a, b| area(a.node).total_cmp(&area(b.node)))
            .map(|f| f.index)
    };
    let (area_i, at) = match t {
        Some(t) => {
            let e = element(c, &w, t)?;
            (area_of(e.i), Some(e))
        }
        None => (largest(), None),
    };
    let vertical = matches!(dir, Direction::Up | Direction::Down);
    let forward = matches!(dir, Direction::Down | Direction::Right);
    let none = |ai: usize, note: String| -> ActResult<Done> {
        let mut d = done("none");
        d.index = Some(ai);
        d.note = note;
        Ok(d)
    };
    let mut bar = None;
    if let Some(ai) = area_i {
        let afr = flat[ai].node.frame.unwrap_or_default();
        let kids: Vec<usize> = flat
            .iter()
            .filter(|f| f.parent == Some(ai))
            .map(|f| f.index)
            .collect();
        bar = kids.iter().copied().find(|&k| {
            flat[k].node.role == "AXScrollBar" && {
                let o = ax::attr_str(w.elements[k].0, "AXOrientation").unwrap_or_default();
                o == if vertical {
                    "AXVerticalOrientation"
                } else {
                    "AXHorizontalOrientation"
                }
            }
        });
        // 1. The scroll bar's value: exact, background, verified by reading it back.
        if let Some(b) = bar {
            if !flat[b].node.enabled {
                return none(
                    ai,
                    "nothing to scroll: the scroll bar is disabled (the content fits)".into(),
                );
            }
            let content = kids
                .iter()
                .copied()
                .filter(|&k| flat[k].node.role != "AXScrollBar")
                .filter_map(|k| flat[k].node.frame)
                .max_by(|a, b| (a.w * a.h).total_cmp(&(b.w * b.h)));
            let el = &w.elements[b];
            if let (Some(cf), Some(cur)) = (content, ax::attr_f64(el.0, "AXValue")) {
                let (vis, total) = if vertical { (afr.h, cf.h) } else { (afr.w, cf.w) };
                if total <= vis + 1.0 {
                    return none(ai, "nothing to scroll: the content fits".into());
                }
                let step = pages * vis * 0.9 / (total - vis);
                let want = (cur + if forward { step } else { -step }).clamp(0.0, 1.0);
                if (want - cur).abs() < 1e-6 {
                    return none(
                        ai,
                        format!("already at the {}", if forward { "end" } else { "start" }),
                    );
                }
                if ax::set_number(el.0, "AXValue", want) == 0
                    && ax::attr_f64(el.0, "AXValue").is_some_and(|v| (v - cur).abs() > 1e-6)
                {
                    let mut d = done("ax_scroll_bar");
                    d.index = Some(ai);
                    d.note = format!(
                        "position {:.2} → {:.2}",
                        cur,
                        ax::attr_f64(el.0, "AXValue").unwrap_or(want)
                    );
                    return Ok(d);
                }
            }
        }
        // 2. The scroll area's page actions (macOS 26 exposes them), whole pages only.
        let name = match dir {
            Direction::Up => "AXScrollUpByPage",
            Direction::Down => "AXScrollDownByPage",
            Direction::Left => "AXScrollLeftByPage",
            Direction::Right => "AXScrollRightByPage",
        };
        if flat[ai].node.has_action(name) && (pages - pages.round()).abs() < 1e-6 {
            let n = (pages.round() as usize).max(1);
            let mut err = 0;
            for _ in 0..n {
                err = ax::perform(&w.elements[ai], name, Some(1.0));
                if err != 0 {
                    break;
                }
            }
            if err == 0 {
                let mut d = done("ax_scroll_by_page");
                d.index = Some(ai);
                d.note = format!("{n} × {name}");
                return Ok(d);
            }
            if bar.is_none() {
                return none(
                    ai,
                    format!(
                        "nothing to scroll: no {} scroll bar and {name} refused (AXError {err})",
                        if vertical { "vertical" } else { "horizontal" }
                    ),
                );
            }
        }
    }
    // 3. A wheel at the point asked for, else the area, the element, or the window center
    //    (foreground). A point matters for custom views (a 3D viewport zooms where it is).
    let point = match t {
        Some(Target::Point { x, y }) => Some((*x, *y)),
        _ => None,
    };
    let (x, y) = match (point, area_i.and_then(|a| flat[a].node.frame), &at) {
        (Some(p), _, _) => p,
        (None, Some(f), _) => f.center(),
        (None, None, Some(e)) => center(e)?,
        (None, None, None) => w
            .root
            .frame
            .map(|f| (f.w / 2.0, f.h / 2.0))
            .unwrap_or((100.0, 100.0)),
    };
    let vis = area_i
        .and_then(|a| flat[a].node.frame)
        .map_or(400.0, |f| if vertical { f.h } else { f.w });
    let px = (pages * vis * 0.9).round() as i32;
    let sign = if forward { -1 } else { 1 };
    let (dy, dx) = if vertical { (sign * px, 0) } else { (0, sign * px) };
    let (gx, gy) = c.global(x, y);
    let smart_pref = c.allows_experimental_skylight() && crate::prefs::smart_bg_pointer();
    let bg_tgt = c.bg_target_containing(x, y);
    let wid = bg_tgt.map_or(0, |t| t.window_id);
    let route =
        bg_input::decide_system_pointer_route(smart_pref, c.use_mode(), c.has_foreground(), 0, wid);
    let (method, extra) = if route == PointerRoute::ForegroundLease {
        c.require_effect(NativeEffect::HidEventPost)?;
        c.foreground()?
            .wheel(gx, gy, dy, dx)
            .map_err(|m| fail(codes::POLICY, m))?;
        ("foreground_wheel", String::new())
    } else {
        if let Some(tgt) = bg_tgt {
            input::check_same_app_occlusion(c.pid(), tgt.window_id, gx, gy)
                .map_err(|m| fail(codes::POLICY, m))?;
        }
        let idle_guard = c.idle_guard_for(false);
        let pid = c.pid();
        let win = c.win.clone();
        let before_ax = c.obs.as_ref().map_or(0, Observer::events);
        let obs_ref = c.obs.as_ref();
        let fg_slot = &mut c.fg;
        let out = bg_input::dispatch_smart_pointer(
            route,
            &idle_guard,
            || {
                let tgt = bg_tgt.ok_or_else(|| {
                    BgInputError::InvalidTarget("scroll point outside window or no CGWindowID".into())
                })?;
                crate::overlay::move_to(gx, gy);
                let rep = BgPostEngine::system().scroll_signed(tgt, x, y, dy, dx)?;
                if !verify_signed_pointer_effect(obs_ref, before_ax, &rep) {
                    return Err(BgInputError::DeliveryFailed(
                        axle_core::input::POINTER_VERIFICATION_MISSED_REASON.into(),
                    ));
                }
                Ok(Some(rep.transport))
            },
            || {
                let tgt = bg_tgt.ok_or_else(|| {
                    BgInputError::InvalidTarget("scroll point outside window or no CGWindowID".into())
                })?;
                crate::overlay::move_to(gx, gy);
                BgPostEngine::system()
                    .scroll_signed(tgt, x, y, dy, dx)
                    .map(|r| (Some(r.transport), r))
            },
            |_, rep| verify_signed_pointer_effect(obs_ref, before_ax, rep),
            || {
                let mut fg = Foreground::new(pid);
                fg.enter_guarded(&win, &idle_guard)?;
                *fg_slot = Some(fg);
                fg_slot.as_mut().unwrap().wheel(gx, gy, dy, dx).map_err(|m| {
                    if stop::stopped() {
                        BgInputError::Stopped(m)
                    } else {
                        BgInputError::Refused(m)
                    }
                })?;
                Ok(None)
            },
        )
        .map_err(bg_err_to_fail)?;
        match out {
            SmartPointerOutcome::GhostDisplay { value } => (
                "bg_wheel",
                format!(" via ghost_display ({})", value.unwrap_or("SLEventPostToPid")),
            ),
            SmartPointerOutcome::SignedBackground { report, .. } => {
                ("bg_wheel", format!(" via {}", report.transport))
            }
            SmartPointerOutcome::Foreground { .. } => ("foreground_wheel", String::new()),
        }
    };
    let mut d = done(method);
    d.index = area_i;
    d.note = format!(
        "{px} px{}{extra}",
        if bar.is_some() {
            ""
        } else {
            " (no scroll bar seen)"
        }
    );
    Ok(d)
}

fn area(n: &Node) -> f64 {
    n.frame.map_or(0.0, |f| f.w * f.h)
}

/// Press a menu item by AX. An item that is disabled while the app is in the background (it
/// acts on the front window: Bold, Save, Close) is pressed with the app in front, when
/// `allow_front`; AXPress on a disabled item answers 0 and does nothing, so it is never sent.
/// On macOS 26+, AppKit may keep `AXEnabled = false` cached on a closed `NSMenu` even after the
/// window becomes key, so if the item stays disabled after activation we open its parent menu
/// chain (`parents`) once to force `-[NSMenu update]` / `validateMenuItem:`. Returns a note on how.
fn press_menu_item(
    c: &mut BatchContext,
    find: &dyn Fn(&BatchContext) -> Result<Ax, String>,
    parents: &[&str],
    what: &str,
    repeat: u32,
    allow_front: bool,
) -> ActResult<String> {
    let mut item = find(c).map_err(|m| fail(codes::ACTION_FAILED, m))?;
    let mut note = String::new();
    let mut opened_top: Option<&str> = None;
    if !menu::enabled(&item) {
        if !allow_front {
            return Err(fail(
                codes::ACTION_FAILED,
                format!(
                    "{what} is disabled now{}",
                    if c.front() {
                        ""
                    } else {
                        " (some menu items act only on the app's front window: try front: true)"
                    }
                ),
            ));
        }
        let was_front = c.front();
        if !was_front {
            c.foreground_on_window()?;
        } else if let Some((id, title)) = c.other_main() {
            return Err(fail(
                codes::ACTION_FAILED,
                format!("refused: {what} would act on the app's main window {id} {:?}, and this window could not be made main; nothing was pressed", axle_core::serialize::clip(&title, 60)),
            ));
        }
        let t = Instant::now();
        let refresh_at = if was_front {
            Duration::from_millis(0)
        } else {
            Duration::from_millis(250)
        };
        let cap = if was_front {
            Duration::from_millis(350)
        } else {
            Duration::from_millis(650)
        };
        loop {
            item = match find(c) {
                Ok(it) => it,
                Err(m) => {
                    if let Some(top) = opened_top {
                        menu::close_top(&c.ae, c.pid(), top);
                    }
                    return Err(fail(codes::ACTION_FAILED, m));
                }
            };
            if menu::enabled(&item) {
                break;
            }
            if opened_top.is_none()
                && !parents.is_empty()
                && t.elapsed() >= refresh_at
                && menu::open_chain(&c.ae, parents)
            {
                opened_top = parents.first().copied();
                c.pump_always(Duration::from_millis(120));
                continue;
            }
            if t.elapsed() > cap {
                if let Some(top) = opened_top {
                    menu::close_top(&c.ae, c.pid(), top);
                }
                return Err(fail(
                    codes::ACTION_FAILED,
                    if was_front {
                        format!("{what} is disabled now")
                    } else {
                        format!("{what} is disabled, also with the app in front; nothing was pressed")
                    },
                ));
            }
            c.pump_always(Duration::from_millis(30));
        }
        if !was_front {
            note = "disabled while the app is in the background (it acts on the front window), so pressed with the app in front".into();
        }
    } else {
        // In front or not, the item acts on the main window: make it ours first (Save, Close).
        if let Some((id, title)) = c.other_main() {
            return Err(fail(
                codes::ACTION_FAILED,
                format!("refused: {what} would act on the app's main window {id} {:?}, and this window could not be made main; nothing was pressed", axle_core::serialize::clip(&title, 60)),
            ));
        }
    }
    for _ in 0..repeat.max(1) {
        let e = ax::perform(&item, "AXPress", Some(0.5));
        if e != 0 && e != ax::AX_ERR_CANNOT_COMPLETE {
            if let Some(top) = opened_top.take() {
                menu::close_top(&c.ae, c.pid(), top);
            }
            return Err(fail(
                codes::ACTION_FAILED,
                format!("pressing {what} failed: AX error {e}"),
            ));
        }
        if opened_top.take().is_some() {
            wait_menu_closed(c, &item, Duration::from_millis(1000));
        } else {
            c.pump(Duration::from_millis(30));
        }
    }
    Ok(note)
}

/// Press the menu item that carries `chord` as its shortcut, by AX (works in the background,
/// where shortcuts posted to the pid are ignored). `Ok(None)`: no menu item carries it.
/// `Some((path, note))` otherwise.
fn menu_shortcut(
    c: &mut BatchContext,
    chord: &str,
    repeat: u32,
    allow_front: bool,
) -> ActResult<Option<(String, String)>> {
    let (flags, code, _) = input::parse_chord(chord).map_err(|e| fail(codes::INVALID_PARAMS, e))?;
    let key_name = if chord.ends_with("++") || chord == "+" {
        "+"
    } else {
        chord.rsplit('+').next().unwrap_or(chord)
    };
    let has = |f: u64| flags & f != 0;
    let (shift, opt, ctrl, cmd) = (
        has(input::FLAG_SHIFT),
        has(input::FLAG_OPT),
        has(input::FLAG_CTRL),
        has(input::FLAG_CMD),
    );
    let Some(s) = menu::find_shortcut(&c.ae, key_name, code, shift, opt, ctrl, cmd) else {
        return Ok(None);
    };
    let path_segs: Vec<&str> = s
        .path
        .split(" > ")
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();
    if let Some(reason) = axle_core::policy::destructive_menu_path(&path_segs) {
        return Err(fail(codes::POLICY, reason));
    }
    let parents = menu::parent_chain(&s.path);
    let find = |c: &BatchContext| {
        menu::find_shortcut(&c.ae, key_name, code, shift, opt, ctrl, cmd)
            .map(|s| s.item)
            .ok_or_else(|| "the menu item went away".to_string())
    };
    let note = press_menu_item(
        c,
        &find,
        &parents,
        &format!("{:?} (the item for {chord})", s.path),
        repeat,
        allow_front,
    )?;
    Ok(Some((s.path, note)))
}

/// `menu` step: press the item at `path` (see `press_menu_item`).
pub(super) fn menu_path(c: &mut BatchContext, path: &[String]) -> ActResult<Done> {
    let find = |c: &BatchContext| menu::item(&c.ae, c.pid(), path);
    let parents: Vec<&str> = if path.len() > 1 {
        path[..path.len() - 1].iter().map(String::as_str).collect()
    } else {
        Vec::new()
    };
    let what = format!("menu item {:?}", path.join(" > "));
    let note = press_menu_item(c, &find, &parents, &what, 1, true)?;
    let mut d = done(if note.is_empty() { "menu" } else { "menu_front" });
    d.note = note;
    Ok(d)
}

/// A chord. A shortcut that a menu item carries presses that item by AX (background, and a
/// disabled item says so); `front` sends it at the HID level with the app in front; anything
/// else goes to the pid (text editing keys reach the focused element that way). Background
/// apps ignore menu shortcuts posted to their pid, so the menu lookup comes first.
pub(super) fn key(c: &mut BatchContext, chord: &str, repeat: u32, front: bool) -> ActResult<Done> {
    let (flags, code, _) = input::parse_chord(chord).map_err(|e| fail(codes::INVALID_PARAMS, e))?;
    // Enforce system_chord and Destructive Hardlock on ALL paths (front, remote sheet,
    // menu_shortcut, and pid fallback) using parsed flags and key code.
    let mods = input::mods_of(flags);
    if let Some(why) = axle_core::input::system_chord(mods, code) {
        return Err(fail(
            codes::POLICY,
            format!("refused: {chord} {why} (a system shortcut)"),
        ));
    }
    if let Some(why) =
        axle_core::policy::destructive_chord_for_app(&policy::keys_of(&c.info), mods, code)
    {
        return Err(fail(codes::POLICY, format!("destructive hardlock: {why}")));
    }
    let printable = chord.chars().count() == 1 || chord.eq_ignore_ascii_case("space");
    let cmdish = flags & (input::FLAG_CMD | input::FLAG_CTRL) != 0;
    if printable && !cmdish && focused_is_secure(c) {
        return Err(fail(codes::POLICY, "refused: typing into a secure text field"));
    }
    let repeat = repeat.clamp(1, 100);
    // An out-of-process panel (the save panel) on this window takes every chord, as it would
    // from the keyboard: ⇧⌘G is its Go To, ⌘A selects its field, not the app's menu items.
    let remote_open = !front && remote_sheet(c);
    if cmdish && !front && !remote_open {
        if let Some((path, how)) = menu_shortcut(c, chord, repeat, true)? {
            let mut d = done(if how.is_empty() {
                "menu_shortcut"
            } else {
                "menu_shortcut_front"
            });
            d.note = if how.is_empty() {
                format!("pressed {path:?}")
            } else {
                format!("pressed {path:?}; {how}")
            };
            return Ok(d);
        }
    }
    if front {
        // On the parsed flags and key code, so spellings cannot slip past ("cmd+ ", "⌘+tab",
        // "cmd+$" is cmd+shift+4).
        if let Some(why) = axle_core::input::system_chord(input::mods_of(flags), code) {
            return Err(fail(
                codes::POLICY,
                format!("refused: {chord} {why} (a system shortcut)"),
            ));
        }
        let fg = c.foreground_explicit()?;
        fg.keys(chord, repeat).map_err(|m| fail(codes::POLICY, m))?;
        return Ok(done("foreground_keys"));
    }
    // Plain keys go where the app's keyboard focus is: it must be in this window.
    let k = if cmdish { None } else { Some(focus_here(c)?) };
    if remote_open || k.as_ref().is_some_and(|k| k.remote) {
        if let Some(why) = axle_core::input::system_chord(input::mods_of(flags), code) {
            return Err(fail(
                codes::POLICY,
                format!("refused: {chord} {why} (a system shortcut)"),
            ));
        }
        c.foreground_on_window()?;
        c.pump_always(Duration::from_millis(100));
        // In the background the panel reported no focus, so the secure check had nothing to test.
        if printable && !cmdish && focused_is_secure(c) {
            return Err(fail(codes::POLICY, "refused: typing into a secure text field"));
        }
        let to = key_focus(c).ok().filter(|k| k.el.is_some() && !k.nothing);
        c.fg.as_mut()
            .unwrap()
            .keys(chord, repeat)
            .map_err(|m| fail(codes::POLICY, m))?;
        let mut d = done("foreground_keys");
        d.index = to.as_ref().and_then(|k| k.index);
        let what = to
            .map(|k| format!("to {}, in an out-of-process panel", k.describe()))
            .unwrap_or_else(|| "an out-of-process panel is open on this window".into());
        d.note = format!(
            "{what}: keys posted to the app do not reach it, so it was sent with the app in front"
        );
        return Ok(d);
    }
    c.make_main();
    c.check_physical_modifiers()?;
    if let Some(tgt) = c.bg_target() {
        if c.allows_experimental_skylight() && BgPostEngine::system().is_bg_keyboard_available() {
            BgPostEngine::system()
                .key_chord(tgt, chord, repeat)
                .map_err(bg_err_to_fail)?;
        } else {
            input::chord_to_pid(c.pid(), chord, repeat).map_err(|e| fail(codes::INVALID_PARAMS, e))?;
        }
    } else {
        input::chord_to_pid(c.pid(), chord, repeat).map_err(|e| fail(codes::INVALID_PARAMS, e))?;
    }
    let mut d = done("keys_to_pid");
    if cmdish {
        d.note = "no menu item carries this shortcut; sent to the pid (if nothing changed, retry with front: true)".into();
    } else if let Some(k) = k.filter(|k| k.el.is_some()) {
        d.index = k.index;
        d.note = format!("to {}", k.describe());
    }
    Ok(d)
}

/// Focus the target (if any) and refuse secure fields.
fn focus_for_text(c: &mut BatchContext, t: Option<&Target>) -> ActResult<Option<ResolvedElement>> {
    c.make_main();
    let e = match t {
        Some(t) => {
            let w = c.fresh()?;
            let e = element(c, &w, t)?;
            secure_guard(&e.node)?;
            if let Some(f) = e.node.frame.filter(|f| !f.is_empty()) {
                let (cx, cy) = f.center();
                let (gx, gy) = c.global(cx, cy);
                crate::overlay::move_to(gx, gy);
            }
            ax::set_bool(e.el.0, "AXFocused", true);
            std::thread::sleep(Duration::from_millis(40));
            Some(e)
        }
        None => None,
    };
    if focused_is_secure(c) {
        return Err(fail(
            codes::POLICY,
            "refused: the focused element is a secure text field",
        ));
    }
    Ok(e)
}

// ---------- keyboard focus ----------

/// Where the app's keyboard focus is (`AXFocusedUIElement`) relative to the batch's window:
/// keys posted to the pid go there.
struct KeyFocus {
    el: Option<Ax>,
    /// Its index in a fresh walk of the batch's window, when it is inside it.
    index: Option<usize>,
    node: Option<Node>,
    /// It sits in another window of the app: that window's id and title.
    elsewhere: Option<(u32, String)>,
    /// An out-of-process panel has the keys: the focus is inside a sheet of the batch's window
    /// but in no AX window of its own, or such a sheet is open on the window (the save panel
    /// and its Go To sheet; while the app is in the background it may report no focus at all).
    /// Keys posted to the pid never reach it; HID keys with the app in front do.
    remote: bool,
    /// Only a window or a sheet has the focus: no element inside it does.
    nothing: bool,
}

/// `TextField "name"`: a node's role and label, for notes.
fn short(n: &Node) -> String {
    let role = n.role.trim_start_matches("AX");
    match n.label() {
        Some(l) => format!("{role} {:?}", axle_core::serialize::clip(l, 40)),
        None => role.to_string(),
    }
}

impl KeyFocus {
    fn describe(&self) -> String {
        match (&self.index, &self.node, &self.elsewhere) {
            (Some(i), Some(n), _) => format!("[{i}] {}", short(n)),
            (_, Some(n), Some((id, _))) => format!("{} in window {id}", short(n)),
            (_, Some(n), None) => short(n),
            _ => "no element".into(),
        }
    }

    /// The focused element's text, when it is a text input that shows one.
    fn text(&self) -> Option<String> {
        let el = self.el.as_ref()?;
        let n = self.node.as_ref()?;
        let texty = matches!(
            n.role.as_str(),
            "AXTextField" | "AXTextArea" | "AXComboBox" | "AXSearchField"
        );
        texty.then(|| ax::attr_full_string(el.0, "AXValue")).flatten()
    }
}

fn in_sheet(flat: &[axle_core::Flat<'_>], mut i: usize) -> bool {
    while let Some(p) = flat[i].parent {
        if flat[p].node.role == "AXSheet" {
            return true;
        }
        i = p;
    }
    false
}

/// An out-of-process sheet is open on the batch's window (the system save panel on macOS 26):
/// an AXSheet whose elements report no AXWindow. An in-process sheet's elements report the
/// window they sit in; both kinds are windows of the app's own pid, so that cannot tell them apart.
fn remote_sheet(c: &BatchContext) -> bool {
    ax::children_of(c.win.0, "AXChildren").iter().any(|k| {
        ax::attr_str(k.0, "AXRole").as_deref() == Some("AXSheet") && {
            let kids = ax::children_of(k.0, "AXChildren");
            !kids.is_empty()
                && kids
                    .iter()
                    .take(4)
                    .all(|x| ax::attr_elem(x.0, "AXWindow").is_none())
        }
    })
}

fn key_focus(c: &BatchContext) -> ActResult<KeyFocus> {
    let mut k = KeyFocus {
        el: None,
        index: None,
        node: None,
        elsewhere: None,
        remote: remote_sheet(c),
        nothing: false,
    };
    let Some(f) = ax::attr_elem(c.ae.0, "AXFocusedUIElement") else {
        return Ok(k);
    };
    let w = c.fresh()?;
    let flat = flatten(&w.root);
    k.index = w.elements.iter().position(|e| ax::same(e, &f));
    let fwin = ax::attr_elem(f.0, "AXWindow");
    k.node = Some(match k.index {
        Some(i) => strip(flat[i].node),
        None => {
            let mut n = Node::new(&ax::attr_str(f.0, "AXRole").unwrap_or_else(|| "AXUnknown".into()));
            n.title = ax::attr_str(f.0, "AXTitle");
            n.description = ax::attr_str(f.0, "AXDescription");
            n.identifier = ax::attr_str(f.0, "AXIdentifier");
            n
        }
    });
    if k.index.is_none() {
        if let Some(fw) = &fwin {
            let id = ax::window_id(fw);
            if id != 0
                && id != ax::window_id(&c.win)
                && ax::children_of(c.ae.0, "AXWindows")
                    .iter()
                    .any(|x| ax::window_id(x) == id)
            {
                k.elsewhere = Some((id, ax::attr_str(fw.0, "AXTitle").unwrap_or_default()));
            }
        }
    }
    k.remote |= fwin.is_none() && k.index.is_some_and(|i| in_sheet(&flat, i));
    k.nothing = k
        .node
        .as_ref()
        .is_some_and(|n| matches!(n.role.as_str(), "AXWindow" | "AXSheet" | "AXApplication"));
    k.el = Some(f);
    Ok(k)
}

/// Before sending keys to the pid: the focus must be in this window. If it is in another window
/// of the app, make ours main and look again; if it stays there, refuse (the keys would land in
/// another document).
fn focus_here(c: &mut BatchContext) -> ActResult<KeyFocus> {
    let mut k = key_focus(c)?;
    if k.remote {
        // Keys go with the app in front, to this window (foreground_on_window checks that).
        return Ok(k);
    }
    if k.elsewhere.is_some() {
        c.make_main();
        c.pump_always(Duration::from_millis(40));
        k = key_focus(c)?;
    }
    if let Some((id, title)) = &k.elsewhere {
        return Err(fail(
            codes::ACTION_FAILED,
            format!(
                "refused: the app's keyboard focus is in its window {id} {:?}, not this one ({}), so the keys would land there; nothing was sent. Act on window {id}, or click into this window first",
                axle_core::serialize::clip(title, 60),
                ax::window_id(&c.win)
            ),
        ));
    }
    Ok(k)
}

/// Is `d` the element `a` or inside it (by AXParent).
fn ax_within(a: &Ax, d: &Ax) -> bool {
    if ax::same(a, d) {
        return true;
    }
    let mut p = ax::attr_elem(d.0, "AXParent");
    for _ in 0..40 {
        match p {
            Some(x) if ax::same(a, &x) => return true,
            Some(x) => p = ax::attr_elem(x.0, "AXParent"),
            None => return false,
        }
    }
    false
}

/// One element holds the other (a field and its inner text view, a web area and its field).
fn ax_related(a: &Ax, b: &Ax) -> bool {
    ax_within(a, b) || ax_within(b, a)
}

/// Type text, then check it arrived: the focused element's text must change (polled, as the
/// app may apply keys late). Keys go to the pid; a field in an out-of-process panel gets HID
/// keys with the app in front. Refused before sending when the focus is in another window or
/// on no element, or when a target did not take the focus.
pub(super) fn type_text(c: &mut BatchContext, text: &str, t: Option<&Target>) -> ActResult<Done> {
    let target = focus_for_text(c, t)?;
    let mut k = focus_here(c)?;
    let remote = k.remote;
    if remote {
        // In front, the panel reports its focused field: look again, to check the typing.
        c.foreground_on_window()?;
        c.pump_always(Duration::from_millis(150));
        // In the background the panel reported no focus, so the secure check had nothing to test.
        if focused_is_secure(c) {
            return Err(fail(
                codes::POLICY,
                "refused: the focused element is a secure text field",
            ));
        }
        k = key_focus(c)?;
    }
    // Elements, not indices: the walks before and after focusing may number them differently.
    if let (Some(e), Some(f), Some(_)) = (&target, &k.el, k.index) {
        if !ax_related(&e.el, f) {
            return Err(fail(
                codes::ACTION_FAILED,
                format!(
                    "refused: [{}] did not take the keyboard focus (it is on {}); nothing was typed",
                    e.i,
                    k.describe()
                ),
            ));
        }
    }
    if k.nothing {
        return Err(fail(
            codes::ACTION_FAILED,
            format!("refused: no element has the keyboard focus (only {}), so the keys would go nowhere; give `type` a target, or wait_for the field to take the focus; nothing was typed", k.describe()),
        ));
    }
    let before = k.text();
    let sel_before =
        k.el.as_ref()
            .and_then(|f| ax::attr_full_string(f.0, "AXSelectedText"));
    let (n, method) = if remote {
        let n =
            c.fg.as_mut()
                .unwrap()
                .type_text(text)
                .map_err(|m| fail(codes::POLICY, m))?;
        (n, "foreground_keys")
    } else if let Some(tgt) = c.bg_target() {
        c.check_physical_modifiers()?;
        let n = if c.allows_experimental_skylight() && BgPostEngine::system().is_bg_keyboard_available()
        {
            BgPostEngine::system()
                .type_text(tgt, text)
                .map_err(bg_err_to_fail)?
        } else {
            input::type_to_pid(c.pid(), text)
        };
        (n, "keys_to_pid")
    } else {
        c.check_physical_modifiers()?;
        (input::type_to_pid(c.pid(), text), "keys_to_pid")
    };
    if crate::stop::stopped() {
        return Err(stopped_fail(format!(
            "typed {n} of {} chars",
            text.chars().count()
        )));
    }
    let mut d = done(method);
    let into = format!("into {}", k.describe());
    let route = if remote {
        "; the field is in an out-of-process panel, which keys posted to the app do not reach, so it was typed with the app in front"
    } else {
        ""
    };
    d.note = match (&k.el, before) {
        (Some(f), Some(b)) => {
            let t0 = Instant::now();
            let mut now = ax::attr_full_string(f.0, "AXValue");
            while now.as_deref() == Some(b.as_str()) && t0.elapsed() < Duration::from_millis(600) {
                c.pump_always(Duration::from_millis(25));
                now = ax::attr_full_string(f.0, "AXValue");
            }
            let same_text = sel_before.as_deref() == Some(text);
            let moves_focus = text.contains(['\n', '\r', '\t']);
            if now.as_deref() == Some(b.as_str()) && !same_text && !moves_focus {
                return Err(fail(
                    codes::ACTION_FAILED,
                    format!(
                        "typed {n} chars, but {} did not change: the keys did not reach it ({method}). Use set_value on it, or paste; check the field before going on",
                        k.describe()
                    ),
                ));
            }
            if now.is_none() && !ax::alive(f.0) {
                format!("{into}, which went away while typing{route}")
            } else if now.as_deref() == Some(b.as_str()) {
                format!("{into}; unverified: its text did not change (the text has Return or Tab, or already was selected){route}")
            } else {
                format!("{into}{route}")
            }
        }
        (Some(_), None) => format!("{into}; unverified: it shows no text to check{route}"),
        (None, _) => format!("unverified: the app reports no focused element{route}"),
    };
    Ok(match target {
        Some(e) => with(d, &e),
        None => {
            d.index = k.index;
            d
        }
    })
}

fn focused_value(c: &BatchContext) -> Option<String> {
    ax::attr_elem(c.ae.0, "AXFocusedUIElement").and_then(|f| ax::attr_full_string(f.0, "AXValue"))
}

/// Insert `text` at the selection. In order: set AXSelectedText on the focused element
/// (background, the pasteboard is never touched); press Edit > Paste by AX when enabled; cmd+v
/// with the app in front. The last two put the text on the pasteboard and restore the user's
/// items once the paste visibly landed.
pub(super) fn paste(c: &mut BatchContext, text: &str, t: Option<&Target>) -> ActResult<Done> {
    let e = focus_for_text(c, t)?;
    let finish = |d: Done, e: Option<ResolvedElement>| match e {
        Some(e) => with(d, &e),
        None => d,
    };
    if let Some(f) = ax::attr_elem(c.ae.0, "AXFocusedUIElement") {
        if ax::is_settable(f.0, "AXSelectedText") {
            // The selection already is the text: pasting it changes nothing, and the value
            // check below could not see the paste.
            if ax::attr_full_string(f.0, "AXSelectedText").as_deref() == Some(text) {
                let mut d = done("ax_selected_text");
                d.note = "the selection already is this text; nothing to change".into();
                return Ok(finish(d, e));
            }
            let before = ax::attr_full_string(f.0, "AXValue");
            if ax::set_string(f.0, "AXSelectedText", text) == 0 {
                c.pump_always(Duration::from_millis(30));
                let now = ax::attr_full_string(f.0, "AXValue");
                // Any change means the insert happened: never fall through and paste twice.
                if now != before {
                    let mut d = done("ax_selected_text");
                    d.note = if now.as_deref().is_some_and(|v| v.contains(text)) {
                        "inserted at the selection by AX; the pasteboard was not used".into()
                    } else {
                        "inserted by AX, but the field changed the text (a single-line field drops newlines, for one); the pasteboard was not used".into()
                    };
                    return Ok(finish(d, e));
                }
            }
        }
    }
    // An out-of-process panel (the save panel) takes the paste only from the keyboard with the
    // app in front; the app's Edit > Paste would go to the document. In front the panel reports
    // its field, so the secure check and the value check see it.
    let remote = remote_sheet(c);
    if remote {
        c.foreground_on_window()?;
        c.pump_always(Duration::from_millis(100));
        if focused_is_secure(c) {
            return Err(fail(
                codes::POLICY,
                "refused: the focused element is a secure text field",
            ));
        }
    }
    // Read right before the clipboard path, so a change above cannot count as evidence.
    c.require_effect(NativeEffect::PasteboardMutate)?;
    let before = focused_value(c);
    let edits0 = c.obs.as_ref().map_or(0, Observer::edits);
    let mut saved = clip::save();
    clip::put_text(&mut saved, text);
    // Edit > Paste by AX when enabled (background); else cmd+v with the app in front (a
    // background app ignores shortcuts posted to its pid, and its Paste item is disabled).
    let r: Result<&'static str, Fail> = match if remote {
        Ok(None)
    } else {
        menu_shortcut(c, "cmd+v", 1, true)
    } {
        Ok(Some(_)) => Ok("paste_menu"),
        Ok(None) | Err(_) => c
            .foreground()
            .and_then(|fg| fg.keys("cmd+v", 1).map_err(|m| fail(codes::POLICY, m)))
            .map(|_| "paste_foreground_keys"),
    };
    // Put the user's items back only once the paste visibly landed (the focused value changed,
    // or the app reported an edit): restoring too early would paste the user's own clipboard.
    // A stop does not cut this wait short (bounded at 3 s).
    let since = Instant::now();
    let mut landed = false;
    while r.is_ok() && since.elapsed() < Duration::from_millis(3000) {
        c.pump_always(Duration::from_millis(20));
        let edited = c.obs.as_ref().is_some_and(|o| o.edits() > edits0);
        if focused_value(c) != before || (edited && since.elapsed() > Duration::from_millis(100)) {
            landed = true;
            break;
        }
    }
    c.pump_always(Duration::from_millis(80));
    let restored = clip::restore(&saved);
    let how = r?;
    let check = if restored {
        clip::verify(&saved)
    } else {
        Err("someone else changed the pasteboard meanwhile; left as is".into())
    };
    let mut d = done(how);
    d.note = format!(
        "{}; pasteboard: {}",
        if landed {
            "paste landed"
        } else {
            "paste NOT confirmed within 3 s"
        },
        match &check {
            Ok(m) | Err(m) => m.as_str(),
        }
    );
    if !landed {
        return Err(fail(codes::ACTION_FAILED, d.note));
    }
    Ok(finish(d, e))
}

pub(super) fn wait_for(
    c: &mut BatchContext,
    q: &Query,
    gone: bool,
    timeout_ms: Option<u64>,
) -> ActResult<Done> {
    let cap = Duration::from_millis(timeout_ms.unwrap_or(5000).min(WAIT_CAP_MS));
    let t = Instant::now();
    loop {
        if stop::stopped() {
            return Err(stopped_fail(format!("while waiting for {}", show_query(q))));
        }
        let w = c.fresh()?;
        let flat = flatten(&w.root);
        let hits = query::find(&flat, &spec(q));
        let hit = match q.nth {
            Some(n) => hits.get(n).copied(),
            None => hits.first().copied(),
        };
        if hit.is_some() != gone {
            let mut d = done("poll");
            d.index = hit;
            d.note = format!("after {} ms", t.elapsed().as_millis());
            return Ok(d);
        }
        if t.elapsed() >= cap {
            return Err(fail(
                codes::TIMEOUT,
                format!(
                    "{} {} within {} ms",
                    show_query(q),
                    if gone { "still there" } else { "did not appear" },
                    cap.as_millis()
                ),
            ));
        }
        c.pump(Duration::from_millis(100));
    }
}

pub(super) fn wait_for_text(
    c: &mut BatchContext,
    tt: &TextTarget,
    gone: bool,
    timeout_ms: Option<u64>,
) -> ActResult<Done> {
    let cap = Duration::from_millis(timeout_ms.unwrap_or(5000).min(WAIT_CAP_MS));
    let t = Instant::now();
    // Any match counts, so the first one is enough (nth 0); offsets do not matter here.
    let probe = TextTarget {
        nth: Some(tt.nth.unwrap_or(0)),
        dx: 0.0,
        dy: 0.0,
        ..tt.clone()
    };
    loop {
        if stop::stopped() {
            return Err(stopped_fail(format!(
                "while waiting for text {:?}",
                axle_core::serialize::clip(&tt.text, 60)
            )));
        }
        let w = c.fresh()?;
        let found = match text_hit(c, &w, &probe) {
            Ok(_) => true,
            Err(Fail(e)) if e.code == codes::QUERY => {
                c.notes.borrow_mut().clear();
                false
            }
            Err(f) => return Err(f),
        };
        if found != gone {
            let mut d = done("ocr_poll");
            d.note = format!("after {} ms", t.elapsed().as_millis());
            if gone {
                c.notes.borrow_mut().clear();
            }
            return Ok(d);
        }
        if t.elapsed() >= cap {
            c.notes.borrow_mut().clear();
            let what = format!("text {:?}", axle_core::serialize::clip(&tt.text, 60));
            return Err(fail(
                codes::TIMEOUT,
                format!(
                    "{what} {} within {} ms",
                    if gone { "still there" } else { "did not appear" },
                    cap.as_millis()
                ),
            ));
        }
        c.pump(Duration::from_millis(150));
    }
}

/// Lines of an element's text (its value, else its title or description): the last `tail`
/// (default 40) or the first `head`, at most `READ_CAP` characters. A text target reads the
/// matched OCR line. Secure fields are refused.
pub(super) fn read(
    c: &mut BatchContext,
    t: &Target,
    tail: Option<usize>,
    head: Option<usize>,
) -> ActResult<Done> {
    let w = c.fresh()?;
    let (text, mut d) = match t {
        Target::Text(tt) => {
            let h = text_hit(c, &w, tt)?;
            (h.line.text, done("ocr"))
        }
        _ => {
            let e = element(c, &w, t)?;
            if is_secure(&e.node) {
                return Err(fail(
                    codes::POLICY,
                    format!("refused: [{}] is a secure text field; axle never reads one", e.i),
                ));
            }
            let n = &e.node;
            // The walked value is clipped (start and end); a log needs all of it.
            // A heading reads as its section; an element with no text of its own (a web
            // paragraph: runs and links) as the text inside it.
            let flat = flatten(&w.root);
            if let Some(t) = axle_core::readtext::read_text(&flat, e.i) {
                let how = if n.role == "AXHeading" {
                    "ax_section"
                } else {
                    "ax_subtree"
                };
                (t, with(done(how), &e))
            } else {
                let value = ax::full_value(e.el.0)
                    .filter(|s| !s.is_empty())
                    .or_else(|| n.value.clone());
                let text = [&value, &n.title, &n.description]
                    .into_iter()
                    .find_map(|v| v.clone().filter(|s| !s.is_empty()))
                    .unwrap_or_default();
                (text, with(done("ax_value"), &e))
            }
        }
    };
    // A log is read from its end; a section or a paragraph from its start.
    let head = if tail.is_none()
        && head.is_none()
        && matches!(d.method.as_deref(), Some("ax_section" | "ax_subtree"))
    {
        Some(40)
    } else {
        head
    };
    let all: Vec<&str> = text.lines().collect();
    let total = all.len();
    let picked: Vec<&str> = match head {
        Some(hn) => all.iter().take(hn.max(1)).copied().collect(),
        None => {
            let k = tail.unwrap_or(40).max(1);
            all[total.saturating_sub(k)..].to_vec()
        }
    };
    let mut out = picked.join("\n");
    let mut cut = false;
    if out.chars().count() > READ_CAP {
        cut = true;
        out = if head.is_some() {
            out.chars().take(READ_CAP).collect()
        } else {
            let n = out.chars().count();
            out.chars().skip(n - READ_CAP).collect()
        };
    }
    d.note = format!(
        "{} of {} lines{}",
        picked.len(),
        total,
        if cut {
            format!(", clipped to {READ_CAP} chars")
        } else {
            String::new()
        }
    );
    d.text = Some(out);
    Ok(d)
}

const READ_CAP: usize = 4000;

/// The app and this window in front for the rest of the batch; the user's front app comes back
/// after it, unless `stay`.
pub(super) fn raise(c: &mut BatchContext, stay: bool) -> ActResult<Done> {
    c.require_effect(NativeEffect::AxRaise)?;
    c.foreground_explicit()?;
    if let Some(fg) = c.fg.as_mut() {
        fg.keep_front |= stay;
    }
    ax::perform(&c.win, "AXRaise", None);
    let mut d = done("activate_raise");
    d.note = if stay {
        "the app stays in front after the batch".into()
    } else {
        "brought to front under ForegroundExplicit (no automatic host focus reactivation on release)"
            .into()
    };
    Ok(d)
}

pub(super) fn wait_for_change(
    c: &mut BatchContext,
    watch: &axle_proto::WatchKind,
    timeout_ms: Option<u64>,
) -> ActResult<Done> {
    match crate::watcher::run_watch(&c.info.name, &c.win, c.obs.as_ref(), watch, timeout_ms) {
        Ok(ok) => {
            let mut d = done(ok.method);
            d.note = format!("{} ({} ms)", ok.reason, ok.elapsed_ms);
            d.verification = Some(axle_core::watch::format_watch_confirmation(
                ok.elapsed_ms,
                &ok.reason,
            ));
            Ok(d)
        }
        Err(crate::watcher::WatchError::Invalid(m)) => Err(fail(codes::INVALID_PARAMS, m)),
        Err(crate::watcher::WatchError::Capture(m)) => Err(fail(codes::CAPTURE, m)),
        Err(crate::watcher::WatchError::WindowGone) => {
            Err(fail(codes::WINDOW_GONE, "the window closed while watching"))
        }
        Err(crate::watcher::WatchError::Stopped { elapsed_ms }) => Err(stopped_fail(format!(
            "while watching {} after {elapsed_ms} ms",
            watch.log_safe_description()
        ))),
        Err(crate::watcher::WatchError::Cancelled { elapsed_ms }) => Err(fail(
            codes::STOPPED,
            format!(
                "watcher cancelled by user after {elapsed_ms} ms; the rest of the batch did not run"
            ),
        )),
        Err(crate::watcher::WatchError::TimedOut { reason, .. }) => Err(fail(codes::TIMEOUT, reason)),
        Err(crate::watcher::WatchError::Failed(m)) => Err(fail(codes::ACTION_FAILED, m)),
    }
}
