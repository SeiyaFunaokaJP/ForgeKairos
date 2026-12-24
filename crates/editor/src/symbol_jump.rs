//! ADR-F109: the jump of what lists places outside the editor (the call graph panel, the type
//! contents hover, the symbol search's index matches) to one of them. "Go back" and the tag
//! history treat it like "go to definition".

use gpui::{Context, Entity, Window};
use language::{Buffer, Point};
use text::Bias;
use workspace::Workspace;

use crate::{Editor, SelectionEffects, scroll::Autoscroll};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JumpKind {
    /// Moves on to the place.
    Open,
    /// Like [`JumpKind::Open`], in the pane next to the active one.
    OpenInAdjacentPane,
    /// Shows the place and leaves the focus where it is. Stepping through a list this way adds
    /// no more to the history than moving the cursor there would.
    Preview,
}

/// Shows `position` of `buffer` in an editor, with the cursor on it.
pub fn jump_to_position(
    workspace: &mut Workspace,
    buffer: Entity<Buffer>,
    position: Point,
    kind: JumpKind,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> Entity<Editor> {
    let origin_editor = workspace.active_item_as::<Editor>(cx);
    let origin = origin_editor.as_ref().and_then(|editor| {
        editor.update(cx, |editor, cx| {
            editor.navigation_entry(editor.selections.newest_anchor().head(), cx)
        })
    });

    let adjacent_pane =
        (kind == JumpKind::OpenInAdjacentPane).then(|| workspace.adjacent_pane(window, cx));
    let requested_pane = adjacent_pane
        .clone()
        .unwrap_or_else(|| workspace.active_pane().clone());
    let editor = workspace.open_project_item::<Editor>(
        adjacent_pane,
        buffer,
        true,
        kind != JumpKind::Preview,
        true,
        true,
        window,
        cx,
    );
    // The workspace learns of a just opened editor's pane only after this update.
    let pane = workspace.pane_for(&editor).unwrap_or(requested_pane);
    let stays_in_editor = origin_editor.as_ref() == Some(&editor);

    // Activating another editor has recorded where the jump started. Moving that editor's
    // cursor would add the place it was left at, which "go back" would then stop at first.
    if !stays_in_editor {
        pane.update(cx, |pane, _| pane.disable_history());
    }
    let moved = editor.update(cx, |editor, cx| {
        let snapshot = editor.buffer().read(cx).snapshot(cx);
        let Some(anchor) = snapshot.as_singleton().and_then(|buffer_snapshot| {
            let position = buffer_snapshot.clip_point(position, Bias::Left);
            snapshot.anchor_in_buffer(buffer_snapshot.anchor_before(position))
        }) else {
            return false;
        };
        let effects = SelectionEffects::scroll(Autoscroll::center()).unfold();
        let effects = if kind == JumpKind::Preview {
            effects
        } else {
            effects.nav_history(true)
        };
        editor.change_selections(effects, window, cx, |selections| {
            selections.select_ranges([anchor..anchor])
        });
        true
    });
    if !stays_in_editor {
        pane.update(cx, |pane, _| pane.enable_history());
    }

    if moved && kind != JumpKind::Preview {
        let mut nav_history = pane.read(cx).nav_history_for_item(&editor);
        let target = editor.update(cx, |editor, cx| {
            // The pane gives a just opened editor its history only after this update.
            if editor.nav_history.is_none() {
                editor.set_nav_history(Some(nav_history.clone()));
            }
            editor.navigation_entry(editor.selections.newest_anchor().head(), cx)
        });
        nav_history.push_tag(origin, target);
    }
    editor
}
