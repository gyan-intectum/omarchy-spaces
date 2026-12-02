//! The safety net: windows left on a hidden restore workspace, by a restore
//! that was killed or a window that opened late, are brought to where you are.

use std::collections::HashSet;

use crate::hypr::{self, Hypr};
use crate::paths;
use crate::placeholder;
use crate::session;
use crate::shell;
use crate::terminal;

use super::restoring::Restoring;
use super::run::window_opened;
use super::{RESTORE_RULE_PREFIX, is_hidden};

/// Whether an event says a window opened on a hidden restore workspace.
pub(crate) fn opens_out_of_sight(event: &str) -> bool {
    window_opened(event).is_some_and(|(_, on, ..)| is_hidden(&on))
}

/// Brings windows left on `special:omarchy-spaces*` to where you are and turns
/// off any leftover `omarchy-spaces-restore-*` window rules, once nobody holds
/// the restore lock. Returns `false` if a restore is currently running.
pub(crate) fn bring_out_strays(hypr: &Hypr) -> bool {
    match session::lock_restore(&paths::state_dir()) {
        Ok(None) => false,
        Ok(Some(_restoring)) => {
            if let Err(e) = hypr.eval(&hypr::disable_rules_with_prefix(RESTORE_RULE_PREFIX)) {
                eprintln!("space: warning: {e:#}");
            }
            bring_out_late(hypr, &mut [], &mut HashSet::new());
            true
        }
        Err(e) => {
            eprintln!("space: warning: {e:#}");
            true
        }
    }
}

/// Moves windows still sitting on hidden workspaces: placeholders are closed,
/// windows whose token matches an unclaimed place move onto their tab with a
/// full arrange, and any other window moves to the active workspace.
pub(super) fn bring_out_late(hypr: &Hypr, spaces: &mut [Restoring], opened: &mut HashSet<String>) {
    let (Ok(clients), Ok(here)) = (hypr.clients(), hypr.active_workspace()) else {
        return;
    };
    let here = hypr::selector_for(&hypr.workspaces().unwrap_or_default(), &here.name);
    for client in clients.iter().filter(|c| is_hidden(&c.workspace.name)) {
        if placeholder::is_placeholder(&client.class, &client.title) {
            if let Err(e) = hypr.dispatch(&hypr::close_window(&client.address)) {
                eprintln!("space: warning: {e:#}");
            }
            continue;
        }
        let found = u32::try_from(client.pid)
            .ok()
            .and_then(|pid| terminal::given(pid, shell::RESTORE))
            .and_then(|token| {
                spaces
                    .iter()
                    .enumerate()
                    .find_map(|(s, space)| Some((s, space.unclaimed_by_token(&token)?)))
            });
        match found {
            Some((s, n)) => {
                spaces[s].finish_slot(hypr, n, Some(client.address.clone()), opened, false)
            }
            None => {
                let moved = hypr.dispatch(&hypr::move_window(Some(&client.address), &here, false));
                let animated =
                    moved.and_then(|()| hypr.dispatch(&hypr::animate_again(&client.address)));
                if let Err(e) = animated {
                    eprintln!("space: warning: {e:#}");
                }
            }
        }
    }
}
