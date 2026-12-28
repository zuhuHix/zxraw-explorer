//! `ui sidebar <verb> [args]` verbs for Quick access pins and saved layouts.
//!
//! Pins are named by their display label (`crate::sidebar::pin_label`: the label, else the file
//! or folder name). Positions in `move-pin` are 1-based, as the list shows them. Paths are
//! resolved inside the script sandbox (`|` separates the two parts of a verb with two values).
//!
//! Quick access:
//! - `pins [label, label…]`: fail unless the pins' labels are exactly these, in this order.
//!   With no arguments it checks that there are no pins.
//! - `pin <path>` / `pin-file <path>`: add a folder or file pin, as the Pin commands do.
//! - `move-pin <from> <to>`: move the pin at position `from` (1-based) to position `to`.
//! - `rename-pin <label> | <new label>`: open the Rename prompt for the pin and accept it with
//!   the new text (a blank text clears the label). The prompt goes through the same accept path
//!   as the `accept` step.
//! - `unpin <label>`: remove the pin.
//! - `click-pin <label>`: what a click on the pin does (open, navigate, or report it missing).
//! - `wait-pin-status <label> present|missing [| seconds]`: wait until the last existence check
//!   of the pin reports that state (default 30 s).
//!
//! Network locations (named by their display label, see `sidebar::network::location_label`):
//! - `net [label, label…]`: fail unless the saved locations are exactly these, in order.
//! - `net-add <path> | <name>`: fill in the "Add network location" dialog and accept it, as
//!   the Add button does. Fails with the dialog's error if it stays open.
//! - `net-add-fails <path>`: the same, but the dialog must refuse the path.
//! - `net-rename <label> | <new label>`: rename through the Rename prompt (blank: default).
//! - `net-remove <label>`: remove the location, as its context menu does.
//! - `net-click <label>`: what a click on the location does; fails if the click itself took
//!   longer than 250 ms (it must never wait for the server).
//! - `wait-net-status <label> checking|online|offline|signin|notfound [| seconds]`.
//! - `go <network path>`: what typing the path in the address bar (or clicking a breadcrumb)
//!   does; fails if the call itself took longer than 250 ms.
//! - `responsive <frames> | <ms>`: wait for that many frames; fail if any frame took longer.
//!
//! Saved layouts:
//! - `layouts [name, name…]`: fail unless the saved layouts have exactly these names, in order.
//!   With no arguments it checks that there are none.
//! - `load-layout <name>`: open the layout as "Load layout" does and wait until its folder
//!   checks have answered; fails if there is no such layout (a layout whose folders are missing is reported by its toast instead).
//!
//! Collapsible sections (Layouts, Collections) and their "⋯" menus. Click a header with
//! `ui browser click-control sidebar-<key>` and its menu button with
//! `ui browser click-control sidebar-<key>-menu`, then a menu item with `ui system click-menu`.
//! - `assert-section layouts|collections open|closed`: whether the section shows its items.
//! - `assert-window manage-layouts|collections|new-collection open|closed`: whether that window
//!   is open.
//!
//! Focused tab checks:
//! - `assert-split on|off`: whether the active tab shows two panes.
//! - `assert-view details|grid`: the view mode of the focused pane.
//!
//! Every verb fails with a message on bad arguments; waiting verbs fail after their timeout
//! with the status they last saw.

use std::path::Path;
use std::time::{Duration, Instant};

use super::{Flow, StepState};
use crate::actions;
use crate::app::ZxrawApp;
use crate::modal::{Modal, Prompt, PromptKind};
use crate::settings::ViewMode;
use crate::sidebar::network::{self, location_label};
use crate::sidebar::{activate_pin, pin_label, pin_paths, pin_status};

const WAIT_LIMIT: Duration = Duration::from_secs(30);

pub(super) fn step(
    app: &mut ZxrawApp,
    ctx: &egui::Context,
    verb: &str,
    args: &str,
    st: &mut StepState,
) -> Result<Flow, String> {
    match verb {
        "pins" => {
            let expected = names_list(args);
            let found: Vec<String> = app.settings.pins.iter().map(pin_label).collect();
            if found == expected {
                Ok(Flow::Done)
            } else {
                Err(format!("expected pins {expected:?}, found {found:?}"))
            }
        }
        "pin" | "pin-file" => {
            let path = super::sandboxed(Path::new(one(args)?))?;
            pin_paths(app, vec![(path, verb == "pin-file")]);
            Ok(Flow::Done)
        }
        "move-pin" => {
            let (from, to) = args
                .split_once(char::is_whitespace)
                .ok_or("expected `<from> <to>` (1-based positions)")?;
            let from = position(from)?;
            let to = position(to)?;
            let pins = &mut app.settings.pins;
            if from >= pins.len() || to >= pins.len() {
                return Err(format!(
                    "positions must be between 1 and {}, got {} and {}",
                    pins.len(),
                    from + 1,
                    to + 1
                ));
            }
            // Same effect as the drag-and-drop reorder in the sidebar.
            let pin = pins.remove(from);
            pins.insert(to, pin);
            Ok(Flow::Done)
        }
        "rename-pin" => {
            let (label, text) = args
                .split_once(" | ")
                .ok_or("expected `<label> | <new label>`")?;
            let index = find_pin(app, label.trim())?;
            let path = app.settings.pins[index].path.clone();
            let prompt = Prompt::new(PromptKind::RenamePin { path }, "Rename pin", text.trim());
            match actions::accept(app, Modal::Prompt(prompt)) {
                None => Ok(Flow::Done),
                Some(_) => Err("the rename prompt stayed open".into()),
            }
        }
        "unpin" => {
            let index = find_pin(app, one(args)?)?;
            app.settings.pins.remove(index);
            Ok(Flow::Done)
        }
        "click-pin" => {
            let index = find_pin(app, one(args)?)?;
            activate_pin(app, index);
            Ok(Flow::Done)
        }
        "wait-pin-status" => {
            let (body, timeout) = match args.split_once('|') {
                Some((body, seconds)) => {
                    let seconds = seconds
                        .trim()
                        .parse::<u64>()
                        .map_err(|_| "pin status timeout must be integer seconds")?;
                    if !(1..=120).contains(&seconds) {
                        return Err("pin status timeout must be between 1 and 120 seconds".into());
                    }
                    (body, Duration::from_secs(seconds))
                }
                None => (args, WAIT_LIMIT),
            };
            let (label, state) = body
                .trim()
                .rsplit_once(char::is_whitespace)
                .ok_or("expected `<label> present|missing`")?;
            let want = match state {
                "present" => "Present",
                "missing" => "Missing",
                other => return Err(format!("expected `present` or `missing`, not `{other}`")),
            };
            let index = find_pin(app, label.trim())?;
            let path = app.settings.pins[index].path.clone();
            let status = format!("{:?}", pin_status(app, &path));
            if status == want {
                Ok(Flow::Done)
            } else if elapsed(st) >= timeout {
                Err(format!(
                    "pin `{}` is {status} after {} s, expected {want}",
                    label.trim(),
                    timeout.as_secs()
                ))
            } else {
                Ok(Flow::Wait(format!(
                    "waiting for pin `{}` to be {want}",
                    label.trim()
                )))
            }
        }
        "net" => {
            let expected = names_list(args);
            let found: Vec<String> = app
                .settings
                .network_locations
                .iter()
                .map(location_label)
                .collect();
            if found == expected {
                Ok(Flow::Done)
            } else {
                Err(format!("expected network locations {expected:?}, found {found:?}"))
            }
        }
        "net-add" | "net-add-fails" => {
            let (path, name) = args.split_once(" | ").unwrap_or((args, ""));
            network::open_add_dialog(app, path.trim().to_string());
            if let Some(dialog) = app.sidebar.network.dialog.as_mut()
                && !name.trim().is_empty()
            {
                dialog.name = name.trim().to_string();
            }
            let result = network::accept_dialog(app);
            app.sidebar.network.dialog = None;
            match (verb, result) {
                ("net-add", Ok(())) | ("net-add-fails", Err(_)) => Ok(Flow::Done),
                ("net-add", Err(e)) => Err(format!("the location was refused: {e}")),
                _ => Err(format!("`{}` was accepted", path.trim())),
            }
        }
        "net-rename" => {
            let (label, text) = args
                .split_once(" | ")
                .ok_or("expected `<label> | <new label>`")?;
            let index = find_location(app, label.trim())?;
            let path = app.settings.network_locations[index].path.clone();
            let prompt = Prompt::new(
                PromptKind::RenameNetworkLocation { path },
                "Rename network location",
                text.trim(),
            );
            match actions::accept(app, Modal::Prompt(prompt)) {
                None => Ok(Flow::Done),
                Some(_) => Err("the rename prompt stayed open".into()),
            }
        }
        "net-remove" => {
            let index = find_location(app, one(args)?)?;
            network::remove_location(app, index);
            Ok(Flow::Done)
        }
        "go" => {
            // Not sandboxed: it exists to show that a share path (an unroutable test address)
            // is handed to the listing without the UI thread waiting on it.
            let path = std::path::PathBuf::from(one(args)?);
            if !forge_core::netpath::is_network_path(&path) {
                return Err("`go` takes a network path; use `navigate` for local folders".into());
            }
            let started = Instant::now();
            app.navigate(path);
            let took = started.elapsed();
            if took > Duration::from_millis(250) {
                Err(format!("navigating blocked the UI for {} ms", took.as_millis()))
            } else {
                Ok(Flow::Done)
            }
        }
        "net-click" => {
            let index = find_location(app, one(args)?)?;
            let entry = network::entries(app)
                .into_iter()
                .find(|e| e.saved == Some(index))
                .ok_or("the location has no row")?;
            let started = Instant::now();
            network::activate(app, &entry);
            let took = started.elapsed();
            if took > Duration::from_millis(250) {
                Err(format!("the click blocked the UI for {} ms", took.as_millis()))
            } else {
                Ok(Flow::Done)
            }
        }
        "wait-net-status" => {
            let (body, timeout) = match args.split_once('|') {
                Some((body, seconds)) => {
                    let seconds = seconds
                        .trim()
                        .parse::<u64>()
                        .map_err(|_| "status timeout must be integer seconds")?;
                    if !(1..=120).contains(&seconds) {
                        return Err("status timeout must be between 1 and 120 seconds".into());
                    }
                    (body, Duration::from_secs(seconds))
                }
                None => (args, WAIT_LIMIT),
            };
            let (label, want) = body
                .trim()
                .rsplit_once(char::is_whitespace)
                .ok_or("expected `<label> checking|online|offline|signin|notfound`")?;
            if !["checking", "online", "offline", "signin", "notfound"].contains(&want) {
                return Err(format!("unknown network status `{want}`"));
            }
            let index = find_location(app, label.trim())?;
            let path = app.settings.network_locations[index].path.clone();
            let status = network::status_of(app, &path);
            if status.word() == want {
                Ok(Flow::Done)
            } else if elapsed(st) >= timeout {
                Err(format!(
                    "network location `{}` is {status:?} after {} s, expected {want}",
                    label.trim(),
                    timeout.as_secs()
                ))
            } else {
                Ok(Flow::Wait(format!(
                    "waiting for network location `{}` to be {want}",
                    label.trim()
                )))
            }
        }
        "responsive" => {
            let (frames, ms) = args
                .split_once('|')
                .ok_or("expected `<frames> | <ms>`")?;
            let frames: u32 = frames.trim().parse().map_err(|_| "frames must be a number")?;
            let limit = Duration::from_millis(
                ms.trim()
                    .parse()
                    .map_err(|_| "the frame limit must be milliseconds")?,
            );
            let now = Instant::now();
            // (previous frame, slowest gap so far)
            let (last, worst) = st
                .data
                .as_ref()
                .and_then(|d| d.downcast_ref::<(Instant, Duration)>())
                .copied()
                .unwrap_or((now, Duration::ZERO));
            let worst = worst.max(now - last);
            st.data = Some(Box::new((now, worst)));
            st.phase += 1;
            if worst > limit {
                Err(format!(
                    "a frame took {} ms (limit {} ms)",
                    worst.as_millis(),
                    limit.as_millis()
                ))
            } else if st.phase >= frames {
                Ok(Flow::Done)
            } else {
                ctx.request_repaint();
                Ok(Flow::Wait(format!("frame {} of {frames}", st.phase)))
            }
        }
        "layouts" => {
            let expected = names_list(args);
            let found: Vec<String> = app
                .settings
                .layouts
                .iter()
                .map(|l| l.name.clone())
                .collect();
            if found == expected {
                Ok(Flow::Done)
            } else {
                Err(format!("expected layouts {expected:?}, found {found:?}"))
            }
        }
        "load-layout" => {
            let name = one(args)?;
            // The layout opens once its folder checks answer; wait for that.
            if st.phase == 0 {
                if !crate::layouts::load_by_name(app, name) {
                    return Err(format!("no saved layout named `{name}`"));
                }
                st.phase = 1;
            }
            if crate::layouts::is_loading(app) {
                Ok(Flow::Wait(format!("layout `{name}` is still loading")))
            } else {
                Ok(Flow::Done)
            }
        }
        "assert-split" => {
            let want = on_off(args)?;
            let split = app.tab().right.is_some();
            if split == want {
                Ok(Flow::Done)
            } else {
                Err(format!(
                    "expected the split to be {}, it is {}",
                    on_off_word(want),
                    on_off_word(split)
                ))
            }
        }
        "assert-section" => {
            let (key, want) = key_and_open(args)?;
            let has_items = match key {
                "layouts" => !app.settings.layouts.is_empty(),
                "collections" => !app.ops.collections_ui.sidebar_collections().is_empty(),
                other => return Err(format!("no collapsible section `{other}`")),
            };
            let open = crate::sidebar::section_open(app, key, has_items);
            if open == want {
                Ok(Flow::Done)
            } else {
                Err(format!(
                    "expected the {key} section to be {}, it is {}",
                    open_word(want),
                    open_word(open)
                ))
            }
        }
        "assert-window" => {
            let (name, want) = key_and_open(args)?;
            let open = match name {
                "manage-layouts" => crate::layouts::manage_window_open(app),
                "collections" => app.ops.collections_ui.open,
                "new-collection" => crate::collections_ui::testhook_new_collection_open(app),
                other => return Err(format!("no window `{other}`")),
            };
            // A window opened by a click shows on the next frame; give it a moment.
            if open == want {
                Ok(Flow::Done)
            } else if elapsed(st) < Duration::from_secs(2) {
                ctx.request_repaint();
                Ok(Flow::Wait(format!(
                    "the {name} window is {}",
                    open_word(open)
                )))
            } else {
                Err(format!(
                    "expected the {name} window to be {}, it is {}",
                    open_word(want),
                    open_word(open)
                ))
            }
        }
        "assert-view" => {
            let want = match one(args)? {
                "details" => ViewMode::Details,
                "grid" => ViewMode::Grid,
                "columns" => ViewMode::Columns,
                other => {
                    return Err(format!(
                        "expected `details`, `grid` or `columns`, not `{other}`"
                    ));
                }
            };
            let found = app.pane().view;
            if found == want {
                Ok(Flow::Done)
            } else {
                Err(format!(
                    "expected the focused view {want:?}, found {found:?}"
                ))
            }
        }
        _ => Err(format!("unknown `ui sidebar` verb `{verb}`")),
    }
}

/// Index of the saved network location whose display label is `label`.
fn find_location(app: &ZxrawApp, label: &str) -> Result<usize, String> {
    let locations = &app.settings.network_locations;
    locations
        .iter()
        .position(|l| location_label(l) == label)
        .ok_or_else(|| {
            let shown: Vec<String> = locations.iter().map(location_label).collect();
            format!("no network location labelled `{label}`; locations are {shown:?}")
        })
}

/// Index of the pin whose display label is `label` (case-sensitive, as shown).
fn find_pin(app: &ZxrawApp, label: &str) -> Result<usize, String> {
    let pins = &app.settings.pins;
    pins.iter()
        .position(|pin| pin_label(pin) == label)
        .ok_or_else(|| {
            let shown: Vec<String> = pins.iter().map(pin_label).collect();
            format!("no pin labelled `{label}`; pins are {shown:?}")
        })
}

/// Comma-separated names; an empty argument means an empty list.
fn names_list(args: &str) -> Vec<String> {
    let args = args.trim();
    if args.is_empty() {
        Vec::new()
    } else {
        args.split(',').map(|s| s.trim().to_string()).collect()
    }
}

fn one(args: &str) -> Result<&str, String> {
    let value = args.trim();
    if value.is_empty() {
        Err("expected a value".into())
    } else {
        Ok(value)
    }
}

/// A 1-based list position, converted to an index.
fn position(text: &str) -> Result<usize, String> {
    let n: usize = text
        .trim()
        .parse()
        .map_err(|_| format!("`{}` is not a position", text.trim()))?;
    n.checked_sub(1)
        .ok_or_else(|| "positions start at 1".to_string())
}

fn on_off(args: &str) -> Result<bool, String> {
    match one(args)? {
        "on" => Ok(true),
        "off" => Ok(false),
        other => Err(format!("expected `on` or `off`, not `{other}`")),
    }
}

/// `<key> open|closed`.
fn key_and_open(args: &str) -> Result<(&str, bool), String> {
    let mut parts = args.split_whitespace();
    let (Some(key), Some(state), None) = (parts.next(), parts.next(), parts.next()) else {
        return Err("expected `<name> open|closed`".into());
    };
    match state {
        "open" => Ok((key, true)),
        "closed" => Ok((key, false)),
        other => Err(format!("expected `open` or `closed`, not `{other}`")),
    }
}

fn open_word(open: bool) -> &'static str {
    if open { "open" } else { "closed" }
}

fn on_off_word(on: bool) -> &'static str {
    if on { "on" } else { "off" }
}

fn elapsed(st: &mut StepState) -> Duration {
    st.started.get_or_insert_with(Instant::now).elapsed()
}
