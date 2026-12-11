//! Menu bar paths: `["File", "Save As…"]`. Cocoa menu items can be pressed by AX without
//! opening the menu, which keeps this in the background. Menus some apps build lazily on open
//! get one retry: open the menu bar item (short timeout: the app sits in its menu loop), read
//! again, press, and close with Escape if nothing was pressed.

use std::time::Duration;

use crate::ax::{attr_bool, attr_elem, attr_str, children_of, perform, Ax, AX_ERR_CANNOT_COMPLETE};

fn norm(s: &str) -> String {
    s.trim()
        .trim_end_matches('…')
        .trim_end_matches("...")
        .trim()
        .to_lowercase()
}

fn title(e: &Ax) -> String {
    attr_str(e.0, "AXTitle").unwrap_or_default()
}

/// The AXMenu under a menu bar item or a submenu item.
fn submenu(e: &Ax) -> Option<Ax> {
    children_of(e.0, "AXChildren")
        .into_iter()
        .find(|c| attr_str(c.0, "AXRole").as_deref() == Some("AXMenu"))
}

fn items(menu: &Ax) -> Vec<Ax> {
    children_of(menu.0, "AXChildren")
}

fn find(list: &[Ax], want: &str) -> Option<Ax> {
    let w = norm(want);
    list.iter()
        .find(|e| norm(&title(e)) == w)
        .or_else(|| {
            list.iter()
                .find(|e| norm(&title(e)).starts_with(&w) && !w.is_empty())
        })
        .cloned()
}

fn names(list: &[Ax]) -> String {
    let v: Vec<String> = list.iter().map(title).filter(|t| !t.is_empty()).collect();
    v.join(", ")
}

/// A menu item carrying a keyboard shortcut.
pub struct Shortcut {
    pub item: Ax,
    pub path: String,
}

/// `AXMenuItemCmdModifiers` for a chord: 1 shift, 2 option, 4 control, 8 no command.
fn ax_mods(shift: bool, opt: bool, ctrl: bool, cmd: bool) -> i64 {
    (shift as i64) | ((opt as i64) << 1) | ((ctrl as i64) << 2) | ((!cmd as i64) << 3)
}

/// The menu item whose shortcut is this chord (`key` is the key name, `vk` its key code),
/// searching the app's menus except the Apple menu (system commands stay out of reach).
pub fn find_shortcut(
    app: &Ax,
    key: &str,
    vk: u16,
    shift: bool,
    opt: bool,
    ctrl: bool,
    cmd: bool,
) -> Option<Shortcut> {
    let bar = attr_elem(app.0, "AXMenuBar")?;
    let want_mods = ax_mods(shift, opt, ctrl, cmd);
    // A letter typed with shift is listed as its capital with the shift bit.
    let want_char = key.to_lowercase();
    let mut budget = 3000usize;
    fn walk(
        menu: &Ax,
        trail: &str,
        want_char: &str,
        vk: u16,
        want_mods: i64,
        depth: usize,
        budget: &mut usize,
    ) -> Option<Shortcut> {
        for it in items(menu) {
            if *budget == 0 {
                return None;
            }
            *budget -= 1;
            let t = title(&it);
            let path = if trail.is_empty() {
                t.clone()
            } else {
                format!("{trail} > {t}")
            };
            let ch = attr_str(it.0, "AXMenuItemCmdChar").unwrap_or_default();
            let mods = crate::ax::attr_f64(it.0, "AXMenuItemCmdModifiers").map(|v| v as i64);
            let key_ok = if !ch.trim().is_empty() {
                ch.to_lowercase() == want_char
            } else {
                crate::ax::attr_f64(it.0, "AXMenuItemCmdVirtualKey")
                    .is_some_and(|v| v as u16 == vk && vk != 0)
            };
            if key_ok && mods == Some(want_mods) {
                return Some(Shortcut { item: it, path });
            }
            if depth < 4 {
                if let Some(sub) = submenu(&it) {
                    if let Some(s) = walk(&sub, &path, want_char, vk, want_mods, depth + 1, budget) {
                        return Some(s);
                    }
                }
            }
        }
        None
    }
    for top in items(&bar).into_iter().skip(1) {
        // skip(1): the Apple menu (Force Quit, Lock Screen, Log Out).
        let Some(m) = submenu(&top) else { continue };
        if let Some(s) = walk(&m, &title(&top), &want_char, vk, want_mods, 1, &mut budget) {
            return Some(s);
        }
    }
    None
}

/// Top-level app menus excluding index 0 (the Apple menu: Force Quit, Restart, Shut Down, Log Out).
fn app_top_menus(bar: &Ax) -> Vec<Ax> {
    items(bar).into_iter().skip(1).collect()
}

/// Walk the path and return the final item, or an error naming what was available.
/// Always skips index 0 (the Apple menu) just like [`find_shortcut`].
fn locate(app: &Ax, path: &[String]) -> Result<Ax, String> {
    let first = path.first().ok_or("empty menu path")?;
    if first.trim().eq_ignore_ascii_case("apple") || first.trim() == "" {
        return Err("destructive hardlock: the Apple menu is always blocked".into());
    }
    let bar = attr_elem(app.0, "AXMenuBar").ok_or("the app has no menu bar")?;
    let tops = app_top_menus(&bar);
    let mut cur =
        find(&tops, first).ok_or_else(|| format!("no menu {first:?} (menus: {})", names(&tops)))?;
    for (depth, want) in path.iter().enumerate().skip(1) {
        let m = submenu(&cur).ok_or_else(|| format!("{:?} has no submenu", path[depth - 1]))?;
        let list = items(&m);
        cur = find(&list, want).ok_or_else(|| {
            format!(
                "no item {want:?} in {:?} (items: {})",
                path[depth - 1],
                names(&list)
            )
        })?;
    }
    Ok(cur)
}

/// The item at `path`. A menu some apps build lazily on open gets one retry: open the top menu
/// (short timeout), read again, and close it with Escape if the item is still not there.
pub fn item(app: &Ax, pid: i32, path: &[String]) -> Result<Ax, String> {
    match locate(app, path) {
        Ok(i) => Ok(i),
        Err(first_err) => {
            let Some(first) = path.first() else {
                return Err(first_err);
            };
            if first.trim().eq_ignore_ascii_case("apple") || first.trim() == "" {
                return Err(first_err);
            }
            let bar = attr_elem(app.0, "AXMenuBar").ok_or(first_err.clone())?;
            let top = find(&app_top_menus(&bar), first).ok_or(first_err.clone())?;
            let _ = perform(&top, "AXPress", Some(0.25));
            std::thread::sleep(Duration::from_millis(150));
            locate(app, path).inspect_err(|_| {
                let _ = crate::input::chord_to_pid(pid, "Escape", 1);
            })
        }
    }
}

/// The item is enabled now (AXPress on a disabled item answers 0 and does nothing).
pub fn enabled(item: &Ax) -> bool {
    attr_bool(item.0, "AXEnabled") != Some(false)
}

/// Parent menu titles leading to a menu item given a `"Menu > Submenu > Item"` path string
/// (everything except the leaf item itself).
pub fn parent_chain(path: &str) -> Vec<&str> {
    let parts: Vec<&str> = path
        .split(" > ")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if parts.len() <= 1 {
        Vec::new()
    } else {
        parts[..parts.len() - 1].to_vec()
    }
}

/// Open the top-level menu (and any intermediate submenus in `parents`) with a short AX timeout so
/// AppKit runs `-[NSMenu update]` / `validateMenuItem:` against the active key window and refreshes
/// stale cached `AXEnabled` state on macOS 26+.
pub fn open_chain(app: &Ax, parents: &[&str]) -> bool {
    let Some(&first) = parents.first() else {
        return false;
    };
    if first.trim().eq_ignore_ascii_case("apple") || first.trim() == "" {
        return false;
    }
    let Some(bar) = attr_elem(app.0, "AXMenuBar") else {
        return false;
    };
    let Some(mut cur) = find(&app_top_menus(&bar), first) else {
        return false;
    };
    let err = perform(&cur, "AXPress", Some(0.25));
    if err != 0 && err != AX_ERR_CANNOT_COMPLETE {
        return false;
    }
    for &next in parents.iter().skip(1) {
        std::thread::sleep(Duration::from_millis(60));
        let Some(sub) = submenu(&cur) else { break };
        let Some(child) = find(&items(&sub), next) else {
            break;
        };
        let _ = perform(&child, "AXPress", Some(0.25));
        cur = child;
    }
    true
}

/// Close an open menu chain starting at `top_title` (`AXCancel` first, falling back to a tagged
/// `Escape` to `pid` only if the submenu still has a non-empty on-screen frame).
pub fn close_top(app: &Ax, pid: i32, top_title: &str) {
    if let Some(bar) = attr_elem(app.0, "AXMenuBar") {
        if let Some(top) = find(&items(&bar), top_title) {
            let sub = submenu(&top);
            if let Some(ref m) = sub {
                let _ = perform(m, "AXCancel", Some(0.25));
            }
            let _ = perform(&top, "AXCancel", Some(0.25));
            std::thread::sleep(Duration::from_millis(40));
            let still_open = sub.as_ref().is_some_and(|m| {
                crate::ax::alive(m.0) && crate::ax::screen_frame(m.0).is_some_and(|f| !f.is_empty())
            });
            if !still_open {
                return;
            }
        }
    }
    let _ = crate::input::chord_to_pid(pid, "Escape", 1);
}

/// Pick `value` in a pop-up button's menu. Cocoa often keeps the closed menu readable as the
/// button's child, so try pressing the item directly; else open the menu (short timeout: the
/// app sits in its menu loop), press the item, and close with Escape when it is not there.
pub fn choose_in_popup(popup: &Ax, pid: i32, value: &str) -> Result<String, String> {
    if norm(&attr_str(popup.0, "AXValue").unwrap_or_default()) == norm(value) {
        return Ok("already selected".into());
    }
    if let Some(m) = submenu(popup) {
        if let Some(it) = find(&items(&m), value) {
            let err = perform(&it, "AXPress", Some(0.5));
            if (err == 0 || err == AX_ERR_CANNOT_COMPLETE)
                && norm(&attr_str(popup.0, "AXValue").unwrap_or_default()) == norm(value)
            {
                return Ok("pressed the item without opening the menu".into());
            }
        }
    }
    let _ = perform(popup, "AXPress", Some(0.25));
    std::thread::sleep(Duration::from_millis(150));
    let Some(m) = submenu(popup) else {
        let _ = crate::input::chord_to_pid(pid, "Escape", 1);
        return Err("the pop-up menu did not open".into());
    };
    let list = items(&m);
    match find(&list, value) {
        Some(it) => {
            let err = perform(&it, "AXPress", Some(0.5));
            if err == 0 || err == AX_ERR_CANNOT_COMPLETE {
                Ok("opened the menu and pressed the item".into())
            } else {
                let _ = crate::input::chord_to_pid(pid, "Escape", 1);
                Err(format!("AXPress on {value:?} failed with AXError {err}"))
            }
        }
        None => {
            let _ = crate::input::chord_to_pid(pid, "Escape", 1);
            Err(format!("no item {value:?} (items: {})", names(&list)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parent_chain_extracts_top_and_intermediate_menus() {
        assert_eq!(parent_chain("Format > Uppercase Word"), vec!["Format"]);
        assert_eq!(parent_chain("File > Save"), vec!["File"]);
        assert_eq!(parent_chain("Format > Font > Bold"), vec!["Format", "Font"]);
        assert!(parent_chain("Save").is_empty());
        assert!(parent_chain("").is_empty());
    }
}
