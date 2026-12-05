use std::ops::Range;
use std::rc::{Rc, Weak};

use edit::buffer::{SearchOptions, TextBufferCell};
use edit::framebuffer::IndexedColor;
use edit::helpers::Size;
use edit::icu;
use edit::input::vk;
use edit::tui::{ButtonStyle, Context, ListSelection, Overflow};

use crate::localization::{LocId, loc};
use crate::state::{State, error_log_add};

const MATCH_LIMIT: usize = 200;

struct Hit {
    buffer: Weak<TextBufferCell>,
    generation: u32,
    range: Range<usize>,
    label: String,
}

pub struct FindInFiles {
    query: String,
    options: SearchOptions,
    hits: Vec<Hit>,
    searched: bool,
    truncated: bool,
    revision: u64,
}

pub fn open(state: &mut State) {
    state.find_in_files = Some(FindInFiles {
        query: state.search_needle.clone(),
        options: state.search_options,
        hits: Vec::new(),
        searched: false,
        truncated: false,
        revision: 0,
    });
}

pub fn draw(ctx: &mut Context, state: &mut State) {
    let Some(mut search) = state.find_in_files.take() else { return };
    let width = (ctx.size().width - 8).clamp(1, 110);
    let height = (ctx.size().height - 10).max(1);
    let mut selected = None;

    ctx.modal_begin("find-in-files", loc(LocId::FindInOpenFiles));
    let mut changed = ctx.editline("query", &mut search.query);
    ctx.attr_intrinsic_size(Size { width, height: 1 });
    ctx.inherit_focus();
    let submit = ctx.is_focused() && ctx.consume_shortcut(vk::RETURN);

    ctx.table_begin("options");
    ctx.inherit_focus();
    ctx.table_next_row();
    ctx.inherit_focus();
    changed |= ctx.checkbox("case", loc(LocId::SearchMatchCase), &mut search.options.match_case);
    ctx.inherit_focus();
    changed |= ctx.checkbox("word", loc(LocId::SearchWholeWord), &mut search.options.whole_word);
    ctx.inherit_focus();
    changed |= ctx.checkbox("regex", loc(LocId::SearchUseRegex), &mut search.options.use_regex);
    ctx.inherit_focus();
    let submit =
        ctx.button("search", loc(LocId::FindInOpenFilesSearch), ButtonStyle::action()) || submit;
    ctx.table_end();

    if changed {
        search.hits.clear();
        search.searched = false;
        search.truncated = false;
    }
    if !search.hits.is_empty() {
        let height = height.min(search.hits.len() as _);
        ctx.next_block_id_mixin(search.revision);
        ctx.scrollarea_begin("results-scroll", Size { width, height });
        ctx.attr_background_rgba(ctx.indexed(IndexedColor::Background));
        ctx.attr_foreground_rgba(ctx.indexed(IndexedColor::Foreground));
        ctx.inherit_focus();
        ctx.list_begin("results");
        ctx.inherit_focus();
        for (idx, hit) in search.hits.iter().enumerate() {
            let activation = ctx.list_item(false, &hit.label);
            ctx.attr_overflow(Overflow::TruncateTail);
            if activation == ListSelection::Activated {
                selected = Some(idx);
            }
        }
        ctx.list_end();
        ctx.scrollarea_end();
    } else if search.searched {
        ctx.label("empty", loc(LocId::FindInOpenFilesEmpty));
    }
    if search.truncated {
        ctx.label("limited", loc(LocId::FindInOpenFilesLimited));
    }

    if ctx.modal_end() {
        return;
    }
    if let Some(idx) = selected {
        let hit = &search.hits[idx];
        if let Some(buffer) = hit.buffer.upgrade()
            && buffer.borrow().generation() == hit.generation
        {
            state.documents.update_active(|doc| Rc::ptr_eq(&doc.buffer, &buffer));
            if state.documents.active().is_some_and(|doc| Rc::ptr_eq(&doc.buffer, &buffer)) {
                let mut buffer = buffer.borrow_mut();
                buffer.cursor_move_to_offset(hit.range.start);
                buffer.selection_update_offset(hit.range.end);
                ctx.needs_rerender();
                return;
            }
        }
        search.hits.clear();
        search.searched = false;
        search.truncated = false;
        ctx.needs_rerender();
    }
    if submit && !search.query.is_empty() {
        match collect_hits(state, &search.query, search.options) {
            Ok(mut hits) => {
                search.truncated = hits.len() > MATCH_LIMIT;
                hits.truncate(MATCH_LIMIT);
                search.hits = hits;
                search.searched = true;
                search.revision = search.revision.wrapping_add(1);
            }
            Err(err) => {
                search.hits.clear();
                search.searched = false;
                search.truncated = false;
                error_log_add(ctx, state, err.into());
            }
        }
        ctx.needs_rerender();
    }
    state.find_in_files = Some(search);
}

fn collect_hits(state: &State, query: &str, options: SearchOptions) -> icu::Result<Vec<Hit>> {
    icu::init()?;
    let mut hits = Vec::new();
    for doc in state.documents.iter().rev() {
        let buffer = doc.buffer.borrow();
        let filename = doc.filename.replace(|ch: char| ch.is_control(), "�");
        let folder = doc
            .dir
            .as_ref()
            .map(|path| format!("  [{}]", path.as_str().replace(|ch: char| ch.is_control(), "�")))
            .unwrap_or_default();
        for found in buffer.search_matches(query, options, MATCH_LIMIT + 1 - hits.len())? {
            hits.push(Hit {
                buffer: Rc::downgrade(&doc.buffer),
                generation: buffer.generation(),
                range: found.range,
                label: format!("{filename}:{}  {}{folder}", found.line, found.preview),
            });
        }
        if hits.len() > MATCH_LIMIT {
            break;
        }
    }
    Ok(hits)
}
