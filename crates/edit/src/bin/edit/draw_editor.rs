// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::rc::Rc;

use edit::framebuffer::IndexedColor;
use edit::helpers::*;
use edit::icu;
use edit::input::{kbmod, vk};
use edit::tui::*;

use crate::apperr;
use crate::localization::*;
use crate::state::*;

pub fn draw_editor(ctx: &mut Context, state: &mut State) {
    if !matches!(state.wants_search.kind, StateSearchKind::Hidden | StateSearchKind::Disabled) {
        draw_search(ctx, state);
    }

    let size = ctx.size();
    // TODO: The layout code should be able to just figure out the height on its own.
    let height_reduction = match state.wants_search.kind {
        StateSearchKind::Search => 4,
        StateSearchKind::Replace => 5,
        _ => 2,
    };

    if let Some(doc) = state.documents.active() {
        ctx.textarea("textarea", doc.buffer.clone());
        ctx.inherit_focus();
    } else {
        ctx.block_begin("empty");
        ctx.block_end();
    }

    ctx.attr_intrinsic_size(Size { width: 0, height: size.height - height_reduction });
}

fn draw_search(ctx: &mut Context, state: &mut State) {
    if let Err(err) = icu::init() {
        error_log_add(ctx, state, err.into());
        state.wants_search.kind = StateSearchKind::Disabled;
        return;
    }

    let Some(doc) = state.documents.active() else {
        state.wants_search.kind = StateSearchKind::Hidden;
        return;
    };

    let mut action = None;
    let mut focus = StateSearchKind::Hidden;

    if state.wants_search.focus {
        state.wants_search.focus = false;
        focus = StateSearchKind::Search;

        // If the selection is empty, focus the search input field.
        // Otherwise, focus the replace input field, if it exists.
        if let Some(selection) = doc.buffer.borrow_mut().extract_user_selection(false) {
            let needle = string_from_utf8_lossy_owned(selection);
            if needle != state.search_needle {
                state.search_needle = needle;
                state.search_failure_buffer = None;
            }
            focus = state.wants_search.kind;
        }
    }

    ctx.block_begin("search");
    ctx.attr_focus_well();
    ctx.attr_background_rgba(state.menubar_color_bg);
    ctx.attr_foreground_rgba(state.menubar_color_fg);
    {
        if ctx.contains_focus() && ctx.consume_shortcut(vk::ESCAPE) {
            state.wants_search.kind = StateSearchKind::Hidden;
        }

        ctx.table_begin("needle");
        ctx.table_set_cell_gap(Size { width: 1, height: 0 });
        {
            {
                ctx.table_next_row();
                ctx.label("label", loc(LocId::SearchNeedleLabel));

                if ctx.editline("needle", &mut state.search_needle) {
                    action = Some(SearchAction::Search);
                }
                if state
                    .search_failure_buffer
                    .as_ref()
                    .and_then(|buffer| buffer.upgrade())
                    .is_some_and(|buffer| Rc::ptr_eq(&buffer, &doc.buffer))
                {
                    let background = ctx
                        .indexed(IndexedColor::Background)
                        .oklab_blend(ctx.indexed_alpha(IndexedColor::Red, 1, 2));
                    ctx.attr_background_rgba(background);
                    ctx.attr_foreground_rgba(ctx.contrasted(background));
                }
                ctx.attr_intrinsic_size(Size { width: COORD_TYPE_SAFE_MAX, height: 1 });
                if focus == StateSearchKind::Search {
                    ctx.steal_focus();
                }
                if ctx.is_focused() && ctx.consume_shortcut(vk::RETURN) {
                    action = Some(SearchAction::Search);
                }
            }

            if state.wants_search.kind == StateSearchKind::Replace {
                ctx.table_next_row();
                ctx.label("label", loc(LocId::SearchReplacementLabel));

                ctx.editline("replacement", &mut state.search_replacement);
                ctx.attr_intrinsic_size(Size { width: COORD_TYPE_SAFE_MAX, height: 1 });
                if focus == StateSearchKind::Replace {
                    ctx.steal_focus();
                }
                if ctx.is_focused() {
                    if ctx.consume_shortcut(vk::RETURN) {
                        action = Some(SearchAction::Replace);
                    } else if ctx.consume_shortcut(kbmod::CTRL_ALT | vk::RETURN) {
                        action = Some(SearchAction::ReplaceAll);
                    }
                }
            }
        }
        ctx.table_end();

        ctx.table_begin("options");
        ctx.table_set_cell_gap(Size { width: 2, height: 0 });
        {
            let mut change = false;
            let mut change_action = Some(SearchAction::Search);

            ctx.table_next_row();

            change |= ctx.checkbox(
                "match-case",
                loc(LocId::SearchMatchCase),
                &mut state.search_options.match_case,
            );
            change |= ctx.checkbox(
                "whole-word",
                loc(LocId::SearchWholeWord),
                &mut state.search_options.whole_word,
            );
            change |= ctx.checkbox(
                "use-regex",
                loc(LocId::SearchUseRegex),
                &mut state.search_options.use_regex,
            );
            if state.wants_search.kind == StateSearchKind::Replace
                && ctx.button("replace-all", loc(LocId::SearchReplaceAll), ButtonStyle::action())
            {
                change = true;
                change_action = Some(SearchAction::ReplaceAll);
            }
            if ctx.button("close", loc(LocId::SearchClose), ButtonStyle::action()) {
                state.wants_search.kind = StateSearchKind::Hidden;
            }

            if change {
                action = change_action;
            }
        }
        ctx.table_end();
    }
    ctx.block_end();

    if let Some(action) = action {
        search_execute(ctx, state, action);
    }
}

pub enum SearchAction {
    Search,
    Replace,
    ReplaceAll,
}

pub fn search_execute(ctx: &mut Context, state: &mut State, action: SearchAction) {
    let Some(doc) = state.documents.active_mut() else {
        return;
    };

    let succeeded = match action {
        SearchAction::Search => doc
            .buffer
            .borrow_mut()
            .find_and_select_match(&state.search_needle, state.search_options)
            .is_ok_and(|found| found || state.search_needle.is_empty()),
        SearchAction::Replace => doc
            .buffer
            .borrow_mut()
            .find_and_replace(
                &state.search_needle,
                state.search_options,
                state.search_replacement.as_bytes(),
            )
            .is_ok(),
        SearchAction::ReplaceAll => doc
            .buffer
            .borrow_mut()
            .find_and_count_replacements(
                &state.search_needle,
                state.search_options,
                state.search_replacement.as_bytes(),
            )
            .is_ok_and(|count| count > 0),
    };
    state.search_failure_buffer = (!succeeded).then(|| Rc::downgrade(&doc.buffer));

    ctx.needs_rerender();
}

pub fn draw_handle_save(ctx: &mut Context, state: &mut State) {
    if let Some(doc) = state.documents.active_mut() {
        if doc.path.is_some() {
            match doc.save() {
                Ok(()) => {}
                Err(apperr::Error::FileChanged) => {
                    state.save_conflict = Some(Rc::downgrade(&doc.buffer));
                    state.wants_close = false;
                    state.wants_exit = false;
                    state.exit_session = None;
                    ctx.needs_rerender();
                }
                Err(err) => error_log_add(ctx, state, err),
            }
        } else {
            // No path? Show the file picker.
            state.wants_file_picker = StateFilePicker::SaveAs;
            state.wants_save = false;
            ctx.needs_rerender();
        }
    }

    state.wants_save = false;
}

pub fn draw_save_conflict(ctx: &mut Context, state: &mut State) {
    if let Some(comparison) = &state.disk_comparison {
        if comparison.draw(ctx) {
            state.disk_comparison = None;
            ctx.needs_rerender();
        }
        return;
    }
    let Some(doc) = state.documents.active_mut().filter(|doc| {
        state
            .save_conflict
            .as_ref()
            .and_then(|buffer| buffer.upgrade())
            .is_some_and(|buffer| Rc::ptr_eq(&buffer, &doc.buffer))
    }) else {
        state.save_conflict = None;
        return;
    };
    let Some(path) = doc.path.as_deref() else {
        state.save_conflict = None;
        return;
    };

    ctx.modal_begin("save-conflict", loc(LocId::SaveFileChangedTitle));
    ctx.block_begin("description");
    ctx.attr_padding(Rect::three(1, 2, 1));
    ctx.label("reload", loc(LocId::SaveFileChangedReloadHint));
    ctx.label("save-as", loc(LocId::SaveFileChangedSaveAsHint));
    ctx.block_end();
    ctx.table_begin("choices");
    ctx.inherit_focus();
    ctx.attr_padding(Rect::three(0, 2, 1));
    ctx.table_set_cell_gap(Size { width: 2, height: 0 });
    ctx.table_next_row();
    ctx.inherit_focus();
    let cancel = ctx.button("cancel", loc(LocId::Cancel), ButtonStyle::action());
    ctx.inherit_focus();
    let save_as = ctx.button("save-as", loc(LocId::FileSaveAs), ButtonStyle::action());
    ctx.inherit_focus();
    let reload = ctx.button("reload", loc(LocId::SaveReloadFromDisk), ButtonStyle::action());
    ctx.inherit_focus();
    let compare = ctx.button("compare", loc(LocId::CompareWithDisk), ButtonStyle::action());
    ctx.table_end();
    let dismissed = ctx.modal_end();

    if compare {
        let result = crate::disk_comparison::DiskComparison::new(
            path,
            &doc.buffer.borrow(),
            doc.disk_encoding,
        );
        match result {
            Ok(comparison) => state.disk_comparison = Some(comparison),
            Err(err) => error_log_add(ctx, state, err),
        }
        ctx.needs_rerender();
    } else if reload {
        if let Err(err) = doc.reread(None) {
            error_log_add(ctx, state, err);
        }
    } else if save_as {
        state.file_picker_pending_dir =
            DisplayablePathBuf::from_path(path.parent().unwrap_or(path).to_owned());
        state.file_picker_pending_name = path.file_name().unwrap_or_default().into();
        state.file_picker_pending_dir_revision =
            state.file_picker_pending_dir_revision.wrapping_add(1);
        state.file_picker_entries = None;
        state.wants_file_picker = StateFilePicker::SaveAs;
    }
    if reload || save_as || cancel || dismissed {
        state.save_conflict = None;
        ctx.needs_rerender();
    }
}

pub fn draw_handle_wants_close(ctx: &mut Context, state: &mut State) {
    let Some(doc) = state.documents.active() else {
        state.wants_close = false;
        return;
    };

    if !doc.buffer.borrow().is_dirty() {
        state.close_active_document();
        state.wants_close = false;
        ctx.needs_rerender();
        return;
    }

    enum Action {
        None,
        Save,
        Discard,
        Cancel,
    }
    let mut action = Action::None;

    ctx.modal_begin("unsaved-changes", loc(LocId::UnsavedChangesDialogTitle));
    let background = ctx.indexed(IndexedColor::Background).oklab_blend(ctx.indexed_alpha(
        IndexedColor::Red,
        1,
        2,
    ));
    ctx.attr_background_rgba(background);
    ctx.attr_foreground_rgba(ctx.contrasted(background));
    {
        let contains_focus = ctx.contains_focus();

        ctx.label("description", loc(LocId::UnsavedChangesDialogDescription));
        ctx.attr_padding(Rect::three(1, 2, 1));

        ctx.table_begin("choices");
        ctx.inherit_focus();
        ctx.attr_padding(Rect::three(0, 2, 1));
        ctx.attr_position(Position::Center);
        ctx.table_set_cell_gap(Size { width: 2, height: 0 });
        {
            ctx.table_next_row();
            ctx.inherit_focus();

            if ctx.button(
                "yes",
                loc(LocId::UnsavedChangesDialogYes),
                ButtonStyle::action().accelerator('S'),
            ) {
                action = Action::Save;
            }
            ctx.inherit_focus();
            if ctx.button(
                "no",
                loc(LocId::UnsavedChangesDialogNo),
                ButtonStyle::action().accelerator('N'),
            ) {
                action = Action::Discard;
            }
            if ctx.button("cancel", loc(LocId::Cancel), ButtonStyle::action()) {
                action = Action::Cancel;
            }

            // Handle accelerator shortcuts
            if contains_focus {
                if ctx.consume_shortcut(vk::S) {
                    action = Action::Save;
                } else if ctx.consume_shortcut(vk::N) {
                    action = Action::Discard;
                }
            }
        }
        ctx.table_end();
    }
    if ctx.modal_end() {
        action = Action::Cancel;
    }

    match action {
        Action::None => return,
        Action::Save => {
            state.wants_save = true;
        }
        Action::Discard => {
            state.close_active_document();
            state.wants_close = false;
        }
        Action::Cancel => {
            state.wants_exit = false;
            state.exit_session = None;
            state.wants_close = false;
        }
    }

    ctx.needs_rerender();
}

pub fn draw_goto_menu(ctx: &mut Context, state: &mut State) {
    let mut done = false;

    if let Some(doc) = state.documents.active_mut() {
        ctx.modal_begin("goto", loc(LocId::FileGoto));
        {
            if ctx.editline("goto-line", &mut state.goto_target) {
                state.goto_invalid = false;
            }
            if state.goto_invalid {
                let background = ctx
                    .indexed(IndexedColor::Background)
                    .oklab_blend(ctx.indexed_alpha(IndexedColor::Red, 1, 2));
                ctx.attr_background_rgba(background);
                ctx.attr_foreground_rgba(ctx.contrasted(background));
            }

            ctx.attr_intrinsic_size(Size { width: 24, height: 1 });
            ctx.steal_focus();

            if ctx.consume_shortcut(vk::RETURN) {
                if let Some(goto) = validate_goto_point(&state.goto_target) {
                    doc.cursor_move_to_goto(goto);
                    doc.buffer.borrow_mut().make_cursor_visible();
                    done = true;
                } else {
                    state.goto_invalid = true;
                }
                ctx.needs_rerender();
            }
        }
        done |= ctx.modal_end();
    } else {
        done = true;
    }

    if done {
        state.wants_goto = false;
        state.goto_target.clear();
        state.goto_invalid = false;
        ctx.needs_rerender();
    }
}

fn validate_goto_point(line: &str) -> Option<Point> {
    let mut coords = [0; 2];
    let (y, x) = line.split_once(':').unwrap_or((line, "1"));
    // Using a loop here avoids 2 copies of the str->int code.
    // This makes the binary more compact.
    for (i, s) in [x, y].iter().enumerate() {
        coords[i] = s.parse::<CoordType>().ok()?;
    }
    // Counting backwards is only supported for lines.
    if coords[0] < 1 {
        return None;
    }
    Some(Point { x: coords[0], y: coords[1] })
}
