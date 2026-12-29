use crate::theme::ThemePalette;
use crate::ui::yaml_highlight::highlight_yaml_line;
use gpui::{
    Animation, AnimationExt, ClipboardItem, Context, CursorStyle, EventEmitter, FocusHandle,
    Focusable, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels,
    Point, ScrollHandle, ShapedLine, SharedString, TextRun, UniformListScrollHandle, canvas, div,
    ease_out_quint, point, prelude::*, pulsating_between, px, uniform_list,
};
use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub enum CodeEditorEvent {
    Changed,
    Save,
    Escape,
    RequestEdit,
    PreviewChanges,
}

const MAX_UNDO_HISTORY: usize = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct CursorPos {
    row: usize,
    col: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DragSelectMode {
    Char,
    Word,
    Line,
}

pub struct CodeEditor {
    focus_handle: FocusHandle,
    lines: Vec<String>,
    max_line_chars: usize,
    cursor: CursorPos,
    selection_anchor: Option<CursorPos>,
    is_selecting: bool,
    drag_mode: DragSelectMode,
    drag_anchor_range: Option<(CursorPos, CursorPos)>,
    undo_stack: Vec<(Vec<String>, CursorPos)>,
    redo_stack: Vec<(Vec<String>, CursorPos)>,
    vscroll: UniformListScrollHandle,
    hscroll: ScrollHandle,
    content_origin_x: Rc<Cell<f32>>,
    row_origin_y: Rc<Cell<(usize, f32)>>,
    read_only_hint_until: Option<Instant>,
    pub read_only: bool,
    pub borderless: bool,
    pub theme: ThemePalette,
    pub font_size: f32,
}

impl EventEmitter<CodeEditorEvent> for CodeEditor {}

impl CodeEditor {
    pub fn new(initial: impl Into<String>, theme: ThemePalette, cx: &mut Context<Self>) -> Self {
        let text = initial.into();
        let lines = split_lines(&text);
        let max_line_chars = compute_max_chars(&lines);
        Self {
            focus_handle: cx.focus_handle(),
            lines,
            max_line_chars,
            cursor: CursorPos { row: 0, col: 0 },
            selection_anchor: None,
            is_selecting: false,
            drag_mode: DragSelectMode::Char,
            drag_anchor_range: None,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            vscroll: UniformListScrollHandle::new(),
            hscroll: ScrollHandle::new(),
            content_origin_x: Rc::new(Cell::new(0.0)),
            row_origin_y: Rc::new(Cell::new((0, 0.0))),
            read_only_hint_until: None,
            read_only: false,
            borderless: false,
            theme,
            // Exact Aptakube Monaco fontSize: base(16) - 2 = 14px, lineHeight: 1.5
            font_size: 14.0,
        }
    }

    pub fn value(&self) -> String {
        self.lines.join("\n")
    }

    pub fn set_value(&mut self, text: impl Into<String>, cx: &mut Context<Self>) {
        self.lines = split_lines(&text.into());
        self.max_line_chars = compute_max_chars(&self.lines);
        self.cursor.row = self.cursor.row.min(self.lines.len().saturating_sub(1));
        self.cursor.col = self.cursor.col.min(self.lines[self.cursor.row].len());
        self.clamp_col();
        self.selection_anchor = None;
        self.is_selecting = false;
        self.drag_anchor_range = None;
        self.undo_stack.clear();
        self.redo_stack.clear();
        cx.notify();
    }

    fn refresh_max_chars(&mut self) {
        self.max_line_chars = compute_max_chars(&self.lines);
    }

    fn selection_range(&self) -> Option<(CursorPos, CursorPos)> {
        let anchor = self.selection_anchor?;
        if anchor == self.cursor {
            None
        } else if anchor < self.cursor {
            Some((anchor, self.cursor))
        } else {
            Some((self.cursor, anchor))
        }
    }

    fn selected_text(&self) -> Option<String> {
        let (start, end) = self.selection_range()?;
        Some(extract_range(&self.lines, start, end))
    }

    fn clear_selection(&mut self) {
        self.selection_anchor = None;
    }

    fn push_undo(&mut self) {
        if self.undo_stack.len() >= MAX_UNDO_HISTORY {
            self.undo_stack.remove(0);
        }
        self.undo_stack.push((self.lines.clone(), self.cursor));
        self.redo_stack.clear();
    }

    fn undo(&mut self, cx: &mut Context<Self>) {
        if let Some((lines, pos)) = self.undo_stack.pop() {
            self.redo_stack.push((self.lines.clone(), self.cursor));
            self.lines = lines;
            self.refresh_max_chars();
            self.cursor.row = pos.row.min(self.lines.len().saturating_sub(1));
            self.cursor.col = pos.col.min(self.lines[self.cursor.row].len());
            self.clamp_col();
            self.clear_selection();
            self.vscroll
                .scroll_to_item(self.cursor.row, gpui::ScrollStrategy::Nearest);
            self.emit_change(cx);
        }
    }

    fn redo(&mut self, cx: &mut Context<Self>) {
        if let Some((lines, pos)) = self.redo_stack.pop() {
            self.undo_stack.push((self.lines.clone(), self.cursor));
            self.lines = lines;
            self.refresh_max_chars();
            self.cursor.row = pos.row.min(self.lines.len().saturating_sub(1));
            self.cursor.col = pos.col.min(self.lines[self.cursor.row].len());
            self.clamp_col();
            self.clear_selection();
            self.vscroll
                .scroll_to_item(self.cursor.row, gpui::ScrollStrategy::Nearest);
            self.emit_change(cx);
        }
    }

    fn show_read_only_hint(&mut self, cx: &mut Context<Self>) {
        let deadline = Instant::now() + Duration::from_millis(2200);
        self.read_only_hint_until = Some(deadline);
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(2250))
                .await;
            let _ = this.update(cx, |ed, cx| {
                if ed
                    .read_only_hint_until
                    .is_some_and(|t| Instant::now() >= t)
                {
                    ed.read_only_hint_until = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn emit_change(&mut self, cx: &mut Context<Self>) {
        self.refresh_max_chars();
        cx.emit(CodeEditorEvent::Changed);
        cx.notify();
    }

    fn clamp_col(&mut self) {
        self.cursor = clamp_pos(&self.lines, self.cursor);
    }

    fn delete_selection_in_place(&mut self) -> bool {
        let Some((start, end)) = self.selection_range() else {
            return false;
        };
        delete_range(&mut self.lines, start, end);
        self.cursor = clamp_pos(&self.lines, start);
        self.clear_selection();
        true
    }

    fn insert_text(&mut self, text: &str, cx: &mut Context<Self>) {
        if self.read_only {
            self.show_read_only_hint(cx);
            return;
        }
        self.push_undo();
        self.delete_selection_in_place();
        self.cursor = insert_at(&mut self.lines, self.cursor, text);
        self.clear_selection();
        self.vscroll
            .scroll_to_item(self.cursor.row, gpui::ScrollStrategy::Nearest);
        self.emit_change(cx);
    }

    fn move_cursor(&mut self, next: CursorPos, extend_selection: bool) {
        if extend_selection {
            if self.selection_anchor.is_none() {
                self.selection_anchor = Some(self.cursor);
            }
        } else {
            self.clear_selection();
        }
        self.cursor = clamp_pos(&self.lines, next);
        if self.selection_anchor == Some(self.cursor) {
            self.clear_selection();
        }
        self.vscroll
            .scroll_to_item(self.cursor.row, gpui::ScrollStrategy::Nearest);
    }

    fn line_range(&self, row: usize) -> (CursorPos, CursorPos) {
        let row = row.min(self.lines.len().saturating_sub(1));
        let start = CursorPos { row, col: 0 };
        let end = if row + 1 < self.lines.len() {
            CursorPos {
                row: row + 1,
                col: 0,
            }
        } else {
            CursorPos {
                row,
                col: self.lines[row].len(),
            }
        };
        (start, end)
    }

    fn shape_editor_line(&self, line: &str, window: &gpui::Window) -> ShapedLine {
        let font = gpui::Font {
            family: crate::theme::MONO_FONT.into(),
            weight: gpui::FontWeight::NORMAL,
            style: gpui::FontStyle::Normal,
            ..Default::default()
        };
        let text = SharedString::from(line.to_string());
        let run = TextRun {
            len: text.len(),
            font,
            color: self.theme.text_default,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        window
            .text_system()
            .shape_line(text, px(self.font_size), &[run], None)
    }

    fn pos_from_point(&self, position: Point<Pixels>, window: &gpui::Window) -> CursorPos {
        if self.lines.is_empty() {
            return CursorPos { row: 0, col: 0 };
        }
        let row_height = (self.font_size * 1.5).round();
        let (anchor_row, anchor_y) = self.row_origin_y.get();
        let row0_y = anchor_y - (anchor_row as f32) * row_height;
        let raw_row = ((f32::from(position.y) - row0_y) / row_height).floor() as isize;
        let max_row = self.lines.len().saturating_sub(1) as isize;
        if raw_row < 0 {
            return CursorPos { row: 0, col: 0 };
        }
        if raw_row > max_row {
            let last = max_row as usize;
            return CursorPos {
                row: last,
                col: self.lines[last].len(),
            };
        }
        let row = raw_row as usize;
        let line = &self.lines[row];
        if line.is_empty() {
            return CursorPos { row, col: 0 };
        }
        let origin_x = self.content_origin_x.get();
        let rel_x = f32::from(position.x) - origin_x;
        if rel_x <= 0.0 {
            return CursorPos { row, col: 0 };
        }
        let shaped = self.shape_editor_line(line, window);
        let col = shaped.closest_index_for_x(px(rel_x)).min(line.len());
        clamp_pos(&self.lines, CursorPos { row, col })
    }

    fn on_mouse_down(
        &mut self,
        ev: &MouseDownEvent,
        window: &mut gpui::Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus_handle, cx);
        cx.stop_propagation();

        let pos = self.pos_from_point(ev.position, window);
        if ev.click_count >= 3 {
            let (s, e) = self.line_range(pos.row);
            self.drag_mode = DragSelectMode::Line;
            self.drag_anchor_range = Some((s, e));
            self.selection_anchor = Some(s);
            self.cursor = e;
            self.is_selecting = true;
        } else if ev.click_count == 2 {
            let (ws, we) = word_bounds_at(&self.lines[pos.row], pos.col);
            let s = CursorPos {
                row: pos.row,
                col: ws,
            };
            let e = CursorPos {
                row: pos.row,
                col: we,
            };
            self.drag_mode = DragSelectMode::Word;
            self.drag_anchor_range = Some((s, e));
            self.selection_anchor = Some(s);
            self.cursor = e;
            self.is_selecting = true;
        } else {
            self.drag_mode = DragSelectMode::Char;
            self.drag_anchor_range = None;
            if ev.modifiers.shift {
                if self.selection_anchor.is_none() {
                    self.selection_anchor = Some(self.cursor);
                }
                self.cursor = pos;
                self.is_selecting = true;
            } else {
                self.cursor = pos;
                self.selection_anchor = Some(pos);
                self.is_selecting = true;
            }
        }
        cx.notify();
    }

    fn on_mouse_move(
        &mut self,
        ev: &MouseMoveEvent,
        window: &mut gpui::Window,
        cx: &mut Context<Self>,
    ) {
        if !self.is_selecting {
            return;
        }
        if ev.pressed_button != Some(MouseButton::Left) {
            self.is_selecting = false;
            if self.selection_anchor == Some(self.cursor) {
                self.clear_selection();
            }
            cx.notify();
            return;
        }

        let pos = self.pos_from_point(ev.position, window);
        match self.drag_mode {
            DragSelectMode::Char => {
                self.cursor = pos;
            }
            DragSelectMode::Word => {
                let (ws, we) = word_bounds_at(&self.lines[pos.row], pos.col);
                let cur_s = CursorPos {
                    row: pos.row,
                    col: ws,
                };
                let cur_e = CursorPos {
                    row: pos.row,
                    col: we,
                };
                if let Some((as_, ae)) = self.drag_anchor_range {
                    if cur_s < as_ {
                        self.selection_anchor = Some(ae);
                        self.cursor = cur_s;
                    } else {
                        self.selection_anchor = Some(as_);
                        self.cursor = cur_e.max(ae);
                    }
                } else {
                    self.cursor = cur_e;
                }
            }
            DragSelectMode::Line => {
                let (ls, le) = self.line_range(pos.row);
                if let Some((as_, ae)) = self.drag_anchor_range {
                    if ls < as_ {
                        self.selection_anchor = Some(ae);
                        self.cursor = ls;
                    } else {
                        self.selection_anchor = Some(as_);
                        self.cursor = le.max(ae);
                    }
                } else {
                    self.cursor = le;
                }
            }
        }
        self.vscroll
            .scroll_to_item(self.cursor.row, gpui::ScrollStrategy::Nearest);
        cx.notify();
    }

    fn on_mouse_up(
        &mut self,
        _: &MouseUpEvent,
        _window: &mut gpui::Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_selecting {
            self.is_selecting = false;
            if self.selection_anchor == Some(self.cursor) {
                self.clear_selection();
            }
            cx.notify();
        }
    }

    fn on_key_down(
        &mut self,
        event: &KeyDownEvent,
        _window: &mut gpui::Window,
        cx: &mut Context<Self>,
    ) {
        let ks = &event.keystroke;
        let key = ks.key.as_str();
        let shift = ks.modifiers.shift;

        if crate::theme::is_primary_modifier(&ks.modifiers) {
            match key.to_ascii_lowercase().as_str() {
                "a" => {
                    let last_row = self.lines.len().saturating_sub(1);
                    self.selection_anchor = Some(CursorPos { row: 0, col: 0 });
                    self.cursor = CursorPos {
                        row: last_row,
                        col: self.lines[last_row].len(),
                    };
                    cx.notify();
                    cx.stop_propagation();
                    return;
                }
                "c" => {
                    let txt = self.selected_text().unwrap_or_else(|| self.value());
                    cx.write_to_clipboard(ClipboardItem::new_string(txt));
                    cx.stop_propagation();
                    return;
                }
                "x" => {
                    if self.read_only {
                        self.show_read_only_hint(cx);
                    } else if let Some(sel) = self.selected_text() {
                        cx.write_to_clipboard(ClipboardItem::new_string(sel));
                        self.push_undo();
                        self.delete_selection_in_place();
                        self.emit_change(cx);
                    } else {
                        let (s, e) = self.line_range(self.cursor.row);
                        let line_txt = extract_range(&self.lines, s, e);
                        cx.write_to_clipboard(ClipboardItem::new_string(line_txt));
                        self.push_undo();
                        delete_range(&mut self.lines, s, e);
                        self.cursor = clamp_pos(&self.lines, s);
                        self.clear_selection();
                        self.emit_change(cx);
                    }
                    cx.stop_propagation();
                    return;
                }
                "v" => {
                    if self.read_only {
                        self.show_read_only_hint(cx);
                    } else if let Some(txt) = cx.read_from_clipboard().and_then(|i| i.text()) {
                        self.insert_text(&txt, cx);
                    }
                    cx.stop_propagation();
                    return;
                }
                "e" => {
                    self.read_only_hint_until = None;
                    cx.emit(CodeEditorEvent::RequestEdit);
                    cx.stop_propagation();
                    return;
                }
                "s" if !self.read_only => {
                    cx.emit(CodeEditorEvent::Save);
                    cx.stop_propagation();
                    return;
                }
                "p" if !self.read_only => {
                    cx.emit(CodeEditorEvent::PreviewChanges);
                    cx.stop_propagation();
                    return;
                }
                "z" if !self.read_only => {
                    if shift {
                        self.redo(cx);
                    } else {
                        self.undo(cx);
                    }
                    cx.stop_propagation();
                    return;
                }
                "y" if !self.read_only && cfg!(not(target_os = "macos")) => {
                    self.redo(cx);
                    cx.stop_propagation();
                    return;
                }
                "left" => {
                    let row = self.cursor.row;
                    self.move_cursor(CursorPos { row, col: 0 }, shift);
                    cx.notify();
                    cx.stop_propagation();
                    return;
                }
                "right" => {
                    let row = self.cursor.row;
                    let col = self.lines[row].len();
                    self.move_cursor(CursorPos { row, col }, shift);
                    cx.notify();
                    cx.stop_propagation();
                    return;
                }
                "up" => {
                    self.move_cursor(CursorPos { row: 0, col: 0 }, shift);
                    cx.notify();
                    cx.stop_propagation();
                    return;
                }
                "down" => {
                    let last = self.lines.len().saturating_sub(1);
                    let col = self.lines[last].len();
                    self.move_cursor(CursorPos { row: last, col }, shift);
                    cx.notify();
                    cx.stop_propagation();
                    return;
                }
                "backspace" if !self.read_only => {
                    self.push_undo();
                    if !self.delete_selection_in_place() && self.cursor.col > 0 {
                        self.lines[self.cursor.row].drain(0..self.cursor.col);
                        self.cursor.col = 0;
                    }
                    self.emit_change(cx);
                    cx.stop_propagation();
                    return;
                }
                _ => return,
            }
        }

        // Option+Arrow / Alt+Arrow word navigation and Alt+Backspace word delete
        if ks.modifiers.alt && !ks.modifiers.control && !ks.modifiers.platform {
            match key {
                "left" => {
                    let next = prev_word_pos(&self.lines, self.cursor);
                    self.move_cursor(next, shift);
                    cx.notify();
                    cx.stop_propagation();
                    return;
                }
                "right" => {
                    let next = next_word_pos(&self.lines, self.cursor);
                    self.move_cursor(next, shift);
                    cx.notify();
                    cx.stop_propagation();
                    return;
                }
                "backspace" => {
                    if self.read_only {
                        self.show_read_only_hint(cx);
                    } else {
                        self.push_undo();
                        if !self.delete_selection_in_place() {
                            let target = prev_word_pos(&self.lines, self.cursor);
                            if target != self.cursor {
                                delete_range(&mut self.lines, target, self.cursor);
                                self.cursor = clamp_pos(&self.lines, target);
                            }
                        }
                        self.emit_change(cx);
                    }
                    cx.stop_propagation();
                    return;
                }
                _ => {}
            }
        }

        if key == "escape" {
            if self.selection_range().is_some() {
                self.clear_selection();
                cx.notify();
                cx.stop_propagation();
                return;
            }
            if !self.read_only {
                cx.emit(CodeEditorEvent::Escape);
                cx.stop_propagation();
                return;
            }
        }

        match key {
            "up" => {
                cx.stop_propagation();
                let next = if self.cursor.row > 0 {
                    CursorPos {
                        row: self.cursor.row - 1,
                        col: self.cursor.col,
                    }
                } else {
                    CursorPos { row: 0, col: 0 }
                };
                self.move_cursor(next, shift);
                cx.notify();
            }
            "down" => {
                cx.stop_propagation();
                let next = if self.cursor.row + 1 < self.lines.len() {
                    CursorPos {
                        row: self.cursor.row + 1,
                        col: self.cursor.col,
                    }
                } else {
                    let last = self.lines.len().saturating_sub(1);
                    CursorPos {
                        row: last,
                        col: self.lines[last].len(),
                    }
                };
                self.move_cursor(next, shift);
                cx.notify();
            }
            "pageup" => {
                cx.stop_propagation();
                let target_row = self.cursor.row.saturating_sub(20);
                self.move_cursor(
                    CursorPos {
                        row: target_row,
                        col: self.cursor.col,
                    },
                    shift,
                );
                cx.notify();
            }
            "pagedown" => {
                cx.stop_propagation();
                let target_row = (self.cursor.row + 20).min(self.lines.len().saturating_sub(1));
                self.move_cursor(
                    CursorPos {
                        row: target_row,
                        col: self.cursor.col,
                    },
                    shift,
                );
                cx.notify();
            }
            "left" => {
                cx.stop_propagation();
                if !shift {
                    if let Some((start, _)) = self.selection_range() {
                        self.move_cursor(start, false);
                        cx.notify();
                        return;
                    }
                }
                let next = if self.cursor.col > 0 {
                    let prev = self.lines[self.cursor.row][..self.cursor.col]
                        .char_indices()
                        .last()
                        .map(|(i, _)| i)
                        .unwrap_or(0);
                    CursorPos {
                        row: self.cursor.row,
                        col: prev,
                    }
                } else if self.cursor.row > 0 {
                    let r = self.cursor.row - 1;
                    CursorPos {
                        row: r,
                        col: self.lines[r].len(),
                    }
                } else {
                    self.cursor
                };
                self.move_cursor(next, shift);
                cx.notify();
            }
            "right" => {
                cx.stop_propagation();
                if !shift {
                    if let Some((_, end)) = self.selection_range() {
                        self.move_cursor(end, false);
                        cx.notify();
                        return;
                    }
                }
                let len = self.lines[self.cursor.row].len();
                let next = if self.cursor.col < len {
                    let ch_len = self.lines[self.cursor.row][self.cursor.col..]
                        .chars()
                        .next()
                        .map(|c| c.len_utf8())
                        .unwrap_or(1);
                    CursorPos {
                        row: self.cursor.row,
                        col: self.cursor.col + ch_len,
                    }
                } else if self.cursor.row + 1 < self.lines.len() {
                    CursorPos {
                        row: self.cursor.row + 1,
                        col: 0,
                    }
                } else {
                    self.cursor
                };
                self.move_cursor(next, shift);
                cx.notify();
            }
            "home" => {
                cx.stop_propagation();
                self.move_cursor(
                    CursorPos {
                        row: self.cursor.row,
                        col: 0,
                    },
                    shift,
                );
                cx.notify();
            }
            "end" => {
                cx.stop_propagation();
                let col = self.lines[self.cursor.row].len();
                self.move_cursor(
                    CursorPos {
                        row: self.cursor.row,
                        col,
                    },
                    shift,
                );
                cx.notify();
            }
            "enter" => {
                cx.stop_propagation();
                if self.read_only {
                    self.show_read_only_hint(cx);
                    return;
                }
                let base_pos = self
                    .selection_range()
                    .map(|(s, _)| s)
                    .unwrap_or(self.cursor);
                let before_cursor = &self.lines[base_pos.row][..base_pos.col];
                let mut indent: String = before_cursor
                    .chars()
                    .take_while(|c| *c == ' ')
                    .collect();
                if before_cursor.trim_end().ends_with(':') {
                    indent.push_str("  ");
                }
                self.insert_text(&format!("\n{indent}"), cx);
            }
            "tab" => {
                cx.stop_propagation();
                if self.read_only {
                    self.show_read_only_hint(cx);
                    return;
                }
                if let Some((start, end)) = self.selection_range() {
                    if start.row != end.row || shift {
                        let last_row = if end.col == 0 && end.row > start.row {
                            end.row - 1
                        } else {
                            end.row
                        };
                        self.push_undo();
                        if shift {
                            for r in start.row..=last_row {
                                let lead = self.lines[r]
                                    .chars()
                                    .take_while(|c| *c == ' ')
                                    .count()
                                    .min(2);
                                if lead > 0 {
                                    self.lines[r].drain(0..lead);
                                }
                            }
                        } else {
                            for r in start.row..=last_row {
                                self.lines[r].insert_str(0, "  ");
                            }
                        }
                        self.selection_anchor = Some(CursorPos {
                            row: start.row,
                            col: 0,
                        });
                        self.cursor = CursorPos {
                            row: last_row,
                            col: self.lines[last_row].len(),
                        };
                        self.emit_change(cx);
                        return;
                    }
                }
                if shift {
                    let leading_spaces = self.lines[self.cursor.row]
                        .chars()
                        .take_while(|c| *c == ' ')
                        .count()
                        .min(2);
                    if leading_spaces > 0 {
                        self.push_undo();
                        self.lines[self.cursor.row].drain(0..leading_spaces);
                        self.cursor.col = self.cursor.col.saturating_sub(leading_spaces);
                        self.emit_change(cx);
                    }
                } else {
                    self.insert_text("  ", cx);
                }
            }
            "backspace" => {
                cx.stop_propagation();
                if self.read_only {
                    self.show_read_only_hint(cx);
                    return;
                }
                if self.selection_range().is_some() {
                    self.push_undo();
                    self.delete_selection_in_place();
                    self.emit_change(cx);
                } else if self.cursor.col > 0 {
                    self.push_undo();
                    let prev = self.lines[self.cursor.row][..self.cursor.col]
                        .char_indices()
                        .last()
                        .map(|(i, _)| i)
                        .unwrap_or(0);
                    self.lines[self.cursor.row].drain(prev..self.cursor.col);
                    self.cursor.col = prev;
                    self.emit_change(cx);
                } else if self.cursor.row > 0 {
                    self.push_undo();
                    let removed = self.lines.remove(self.cursor.row);
                    self.cursor.row -= 1;
                    self.cursor.col = self.lines[self.cursor.row].len();
                    self.lines[self.cursor.row].push_str(&removed);
                    self.emit_change(cx);
                }
            }
            "delete" => {
                cx.stop_propagation();
                if self.read_only {
                    self.show_read_only_hint(cx);
                    return;
                }
                if self.selection_range().is_some() {
                    self.push_undo();
                    self.delete_selection_in_place();
                    self.emit_change(cx);
                } else {
                    let len = self.lines[self.cursor.row].len();
                    if self.cursor.col < len {
                        self.push_undo();
                        let ch_len = self.lines[self.cursor.row][self.cursor.col..]
                            .chars()
                            .next()
                            .map(|c| c.len_utf8())
                            .unwrap_or(1);
                        self.lines[self.cursor.row]
                            .drain(self.cursor.col..self.cursor.col + ch_len);
                        self.emit_change(cx);
                    } else if self.cursor.row + 1 < self.lines.len() {
                        self.push_undo();
                        let next = self.lines.remove(self.cursor.row + 1);
                        self.lines[self.cursor.row].push_str(&next);
                        self.emit_change(cx);
                    }
                }
            }
            "space" => {
                cx.stop_propagation();
                if self.read_only {
                    self.show_read_only_hint(cx);
                    return;
                }
                self.insert_text(" ", cx);
            }
            _ => {
                if !ks.modifiers.control && !ks.modifiers.platform {
                    if let Some(ch) = &ks.key_char {
                        if !ch.is_empty() && !ch.chars().all(char::is_control) {
                            cx.stop_propagation();
                            if self.read_only {
                                self.show_read_only_hint(cx);
                            } else {
                                self.insert_text(ch, cx);
                            }
                        }
                    } else if !ks.modifiers.alt && key.len() == 1 {
                        cx.stop_propagation();
                        if self.read_only {
                            self.show_read_only_hint(cx);
                        } else {
                            self.insert_text(key, cx);
                        }
                    }
                }
            }
        }
    }
}

fn split_lines(s: &str) -> Vec<String> {
    let normalized = s.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<String> = normalized.split('\n').map(String::from).collect();
    if lines.is_empty() {
        vec![String::new()]
    } else {
        lines
    }
}

fn compute_max_chars(lines: &[String]) -> usize {
    lines.iter().map(|l| l.chars().count()).max().unwrap_or(0)
}

fn clamp_pos(lines: &[String], mut pos: CursorPos) -> CursorPos {
    if lines.is_empty() {
        return CursorPos { row: 0, col: 0 };
    }
    pos.row = pos.row.min(lines.len() - 1);
    let line = &lines[pos.row];
    if pos.col > line.len() {
        pos.col = line.len();
    }
    while pos.col > 0 && !line.is_char_boundary(pos.col) {
        pos.col -= 1;
    }
    pos
}

fn extract_range(lines: &[String], start: CursorPos, end: CursorPos) -> String {
    if lines.is_empty() || start >= end {
        return String::new();
    }
    let start = clamp_pos(lines, start);
    let end = clamp_pos(lines, end);
    if start.row == end.row {
        return lines[start.row][start.col..end.col].to_string();
    }
    let mut out = String::new();
    out.push_str(&lines[start.row][start.col..]);
    for line in &lines[start.row + 1..end.row] {
        out.push('\n');
        out.push_str(line);
    }
    out.push('\n');
    out.push_str(&lines[end.row][..end.col]);
    out
}

fn delete_range(lines: &mut Vec<String>, start: CursorPos, end: CursorPos) {
    if lines.is_empty() || start >= end {
        return;
    }
    let start = clamp_pos(lines, start);
    let end = clamp_pos(lines, end);
    if start.row == end.row {
        lines[start.row].drain(start.col..end.col);
        return;
    }
    let tail = lines[end.row][end.col..].to_string();
    lines[start.row].truncate(start.col);
    lines[start.row].push_str(&tail);
    lines.drain(start.row + 1..=end.row);
}

fn insert_at(lines: &mut Vec<String>, pos: CursorPos, text: &str) -> CursorPos {
    if lines.is_empty() {
        lines.push(String::new());
    }
    let pos = clamp_pos(lines, pos);
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let parts: Vec<&str> = normalized.split('\n').collect();
    let current = lines[pos.row].clone();
    let (before, after) = current.split_at(pos.col);
    if parts.len() == 1 {
        lines[pos.row] = format!("{before}{}{after}", parts[0]);
        CursorPos {
            row: pos.row,
            col: pos.col + parts[0].len(),
        }
    } else {
        lines[pos.row] = format!("{before}{}", parts[0]);
        let last_idx = parts.len() - 1;
        for (i, part) in parts.iter().enumerate().skip(1) {
            let line_str = if i == last_idx {
                format!("{part}{after}")
            } else {
                (*part).to_string()
            };
            lines.insert(pos.row + i, line_str);
        }
        CursorPos {
            row: pos.row + last_idx,
            col: parts[last_idx].len(),
        }
    }
}

#[derive(PartialEq, Eq)]
enum CharClass {
    Word,
    Space,
    Punct,
}

fn char_class(c: char) -> CharClass {
    if c.is_alphanumeric() || c == '_' {
        CharClass::Word
    } else if c.is_whitespace() {
        CharClass::Space
    } else {
        CharClass::Punct
    }
}

fn word_bounds_at(line: &str, byte_col: usize) -> (usize, usize) {
    if line.is_empty() {
        return (0, 0);
    }
    let col = byte_col.min(line.len());
    let chars: Vec<(usize, char)> = line.char_indices().collect();
    let idx = match chars.iter().position(|(b, _)| *b >= col) {
        Some(i) if chars[i].0 == col => i,
        Some(i) => i.saturating_sub(1),
        None => chars.len() - 1,
    };
    let cls = char_class(chars[idx].1);
    let mut start_i = idx;
    while start_i > 0 && char_class(chars[start_i - 1].1) == cls {
        start_i -= 1;
    }
    let mut end_i = idx;
    while end_i + 1 < chars.len() && char_class(chars[end_i + 1].1) == cls {
        end_i += 1;
    }
    let start_byte = chars[start_i].0;
    let end_byte = chars[end_i].0 + chars[end_i].1.len_utf8();
    (start_byte, end_byte)
}

fn prev_word_pos(lines: &[String], pos: CursorPos) -> CursorPos {
    let pos = clamp_pos(lines, pos);
    if pos.col == 0 {
        return if pos.row > 0 {
            let r = pos.row - 1;
            CursorPos {
                row: r,
                col: lines[r].len(),
            }
        } else {
            pos
        };
    }
    let before = &lines[pos.row][..pos.col];
    let chars: Vec<(usize, char)> = before.char_indices().collect();
    let mut i = chars.len();
    while i > 0 && chars[i - 1].1.is_whitespace() {
        i -= 1;
    }
    if i == 0 {
        return CursorPos {
            row: pos.row,
            col: 0,
        };
    }
    let cls = char_class(chars[i - 1].1);
    while i > 0 && char_class(chars[i - 1].1) == cls {
        i -= 1;
    }
    CursorPos {
        row: pos.row,
        col: chars[i].0,
    }
}

fn next_word_pos(lines: &[String], pos: CursorPos) -> CursorPos {
    let pos = clamp_pos(lines, pos);
    let line = &lines[pos.row];
    if pos.col >= line.len() {
        return if pos.row + 1 < lines.len() {
            CursorPos {
                row: pos.row + 1,
                col: 0,
            }
        } else {
            pos
        };
    }
    let after = &line[pos.col..];
    let chars: Vec<(usize, char)> = after.char_indices().collect();
    let mut i = 0;
    while i < chars.len() && chars[i].1.is_whitespace() {
        i += 1;
    }
    if i < chars.len() {
        let cls = char_class(chars[i].1);
        while i < chars.len() && char_class(chars[i].1) == cls {
            i += 1;
        }
    }
    let next_col = if i < chars.len() {
        pos.col + chars[i].0
    } else {
        line.len()
    };
    CursorPos {
        row: pos.row,
        col: next_col,
    }
}

impl Focusable for CodeEditor {
    fn focus_handle(&self, _: &gpui::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for CodeEditor {
    fn render(&mut self, window: &mut gpui::Window, cx: &mut Context<Self>) -> impl IntoElement {
        let focused = self.focus_handle.is_focused(window);
        let theme = self.theme;
        let font_size = self.font_size;
        let row_height = (font_size * 1.5).round(); // Aptakube Monaco lineHeight: 1.5 (21px at 14px)
        let char_w = f32::from(self.shape_editor_line("0", window).width).max(font_size * 0.6);
        let total = self.lines.len();
        // Aptakube Monaco: lineNumbersMinChars: 4 + lineDecorationsWidth: 10
        let gutter_w = if total >= 10000 {
            64.0
        } else if total >= 1000 {
            56.0
        } else {
            50.0
        };
        let gutter_gap = 12.0;

        // Aptakube Monaco background: #1d1d20 (dark) / #f6f6f7 (light) == theme.bg_card
        let editor_bg = theme.bg_card;
        let line_num_color: gpui::Hsla = if theme.is_dark {
            gpui::rgb(0x858585).into()
        } else {
            theme.text_placeholder
        };
        let sel_bg = if focused {
            theme.brand_600.opacity(0.36)
        } else {
            theme.brand_600.opacity(0.18)
        };

        let show_ro_hint = self.read_only
            && self
                .read_only_hint_until
                .is_some_and(|t| Instant::now() < t);

        // Compute content width so horizontal scrolling only activates when lines exceed viewport
        let content_min_w = gutter_w + (self.max_line_chars as f32 * char_w) + 64.0;
        // Include 3 trailing blank virtual rows so the floating bottom-right edit bar never obscures the last lines
        let virtual_count = total + 3;

        let selection = self.selection_range();
        let ox_row_tracker = self.content_origin_x.clone();
        let oy_row_tracker = self.row_origin_y.clone();

        let mut ulist = uniform_list(
            "code-editor-ulist",
            virtual_count,
            cx.processor(move |this, range: std::ops::Range<usize>, window, _cx| {
                let mut rows = Vec::with_capacity(range.len());
                let first_real_row = if range.start < this.lines.len() {
                    Some(range.start)
                } else {
                    None
                };

                for i in range {
                    if i >= this.lines.len() {
                        rows.push(
                            div()
                                .id(("code-pad", i))
                                .h(px(row_height))
                                .w_full()
                                .into_any_element(),
                        );
                        continue;
                    }
                    let line = &this.lines[i];
                    let is_cur_row = i == this.cursor.row;
                    let show_caret = focused && !this.read_only && is_cur_row;
                    let row_bg = if show_caret && selection.is_none() {
                        theme.bg_hover
                    } else {
                        theme.transparent()
                    };

                    let row_sel = selection.and_then(|(s, e)| {
                        if i < s.row || i > e.row {
                            None
                        } else {
                            let sc = if i == s.row { s.col.min(line.len()) } else { 0 };
                            let ec = if i == e.row {
                                e.col.min(line.len())
                            } else {
                                line.len()
                            };
                            let includes_newline = i < e.row;
                            Some((sc, ec, includes_newline))
                        }
                    });

                    // Shape line only when needed for exact caret or selection coordinates
                    let shaped = if (show_caret || row_sel.is_some()) && !line.is_empty() {
                        Some(this.shape_editor_line(line, window))
                    } else {
                        None
                    };

                    let caret_x = if show_caret {
                        let col_byte = this.cursor.col.min(line.len());
                        shaped
                            .as_ref()
                            .map(|s| s.x_for_index(col_byte))
                            .unwrap_or(px(0.0))
                    } else {
                        px(0.0)
                    };

                    let sel_span = row_sel.and_then(|(sc, ec, includes_newline)| {
                        let left_x = shaped
                            .as_ref()
                            .map(|s| s.x_for_index(sc))
                            .unwrap_or(px(0.0));
                        let mut right_x = shaped
                            .as_ref()
                            .map(|s| s.x_for_index(ec))
                            .unwrap_or(px(0.0));
                        if includes_newline {
                            right_x += px((char_w * 0.7).max(6.0));
                        }
                        let w = right_x - left_x;
                        if w > px(0.0) {
                            Some((left_x, w))
                        } else {
                            None
                        }
                    });

                    let mut content_el = div()
                        .relative()
                        .flex_1()
                        .h_full()
                        .flex()
                        .items_center()
                        .whitespace_nowrap();

                    if first_real_row == Some(i) {
                        let ox = ox_row_tracker.clone();
                        let oy = oy_row_tracker.clone();
                        content_el = content_el.child(
                            canvas(
                                move |bounds, _, _| {
                                    ox.set(f32::from(bounds.origin.x));
                                    oy.set((i, f32::from(bounds.origin.y)));
                                },
                                |_, _, _, _| {},
                            )
                            .absolute()
                            .inset_0(),
                        );
                    }

                    if let Some((sel_left, sel_w)) = sel_span {
                        content_el = content_el.child(
                            div()
                                .absolute()
                                .left(sel_left)
                                .top_0()
                                .w(sel_w)
                                .h(px(row_height))
                                .bg(sel_bg),
                        );
                    }

                    content_el = content_el.child(
                        div()
                            .relative()
                            .child(highlight_yaml_line(line, &theme)),
                    );

                    if show_caret {
                        content_el = content_el.child(
                            div()
                                .id("code-editor-caret")
                                .absolute()
                                .left(caret_x)
                                .top(px(2.0))
                                .w(px(1.5))
                                .h(px((row_height - 4.0).max(12.0)))
                                .bg(theme.text_strong)
                                .with_animation(
                                    "caret-blink",
                                    Animation::new(Duration::from_millis(1060))
                                        .repeat()
                                        .with_max_fps(12.0)
                                        .with_easing(pulsating_between(0.15, 1.0)),
                                    |el, alpha| el.opacity(alpha),
                                ),
                        );
                    }

                    rows.push(
                        div()
                            .id(("code-line", i))
                            .flex()
                            .items_center()
                            .w_full()
                            .h(px(row_height))
                            .pr(px(20.0))
                            .bg(row_bg)
                            .child(
                                div()
                                    .w(px(gutter_w))
                                    .flex_shrink_0()
                                    .pr(px(gutter_gap))
                                    .text_right()
                                    .text_size(px(font_size))
                                    .text_color(if is_cur_row && focused {
                                        theme.text_muted
                                    } else {
                                        line_num_color
                                    })
                                    .child(format!("{}", i + 1)),
                            )
                            .child(content_el)
                            .into_any_element(),
                    );
                }
                rows
            }),
        )
        .flex_1()
        .min_h_0()
        .w_full()
        .pt(px(10.0)) // Aptakube Monaco padding: { top: 10 }
        .track_scroll(&self.vscroll);
        ulist.style().restrict_scroll_to_axis = Some(true);

        let hs_wheel = self.hscroll.clone();

        let hscroll_container = div()
            .id("code-editor-hscroll")
            .size_full()
            .overflow_x_scroll()
            .restrict_scroll_to_axis()
            .track_scroll(&self.hscroll)
            .on_scroll(cx.listener(move |_, ev: &gpui::ScrollEvent, window, cx| {
                if ev.modifiers.shift {
                    let delta = ev.delta.pixel_delta(window.line_height());
                    if delta.x == px(0.0) && delta.y != px(0.0) {
                        let max_ox = f32::from(hs_wheel.max_offset().x);
                        if max_ox > 0.5 {
                            let cur = f32::from(hs_wheel.offset().x);
                            let next = (cur + f32::from(delta.y)).clamp(-max_ox, 0.0);
                            hs_wheel.set_offset(point(px(next), px(0.0)));
                            cx.stop_propagation();
                            cx.notify();
                        }
                    }
                }
            }))
            .child(
                div()
                    .relative()
                    .flex()
                    .flex_col()
                    .h_full()
                    .min_w_full()
                    .w(px(content_min_w))
                    .child(ulist),
            );

        let mut wrapper = div()
            .relative()
            .size_full()
            .bg(editor_bg)
            .font_family(crate::theme::MONO_FONT)
            .font_weight(gpui::FontWeight::NORMAL)
            .text_size(px(font_size))
            .cursor(CursorStyle::IBeam)
            .track_focus(&self.focus_handle)
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_key_down(cx.listener(Self::on_key_down));

        if !self.borderless {
            wrapper = wrapper
                .border_1()
                .border_color(if focused && !self.read_only {
                    theme.border_focus
                } else {
                    theme.border_default
                })
                .rounded(px(6.0))
                .overflow_hidden();
        }

        wrapper.child(hscroll_container).when(show_ro_hint, |el| {
            let shortcut = if cfg!(target_os = "macos") {
                "⌘E"
            } else {
                "Ctrl+E"
            };
            el.child(
                div()
                    .id("code-ro-hint")
                    .absolute()
                    .top(px(10.0))
                    .right(px(16.0))
                    .px(px(10.0))
                    .py(px(6.0))
                    .rounded(px(6.0))
                    .bg(theme.bg_default)
                    .border_1()
                    .border_color(theme.border_default)
                    .shadow_md()
                    .font_family(crate::theme::UI_FONT)
                    .text_size(px(12.5))
                    .text_color(theme.text_muted)
                    .child(format!(
                        "Cannot edit in read-only mode. Use {shortcut} to enable editing."
                    ))
                    .with_animation(
                        "ro-hint-in",
                        Animation::new(Duration::from_millis(150)).with_easing(ease_out_quint()),
                        |el, t| el.opacity(t).mt(px((1.0 - t) * -4.0)),
                    ),
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_and_delete_multiline_selection() {
        let mut lines = split_lines("apiVersion: v1\nkind: Secret\nmetadata:\n  name: demo");
        let start = CursorPos { row: 0, col: 12 }; // "v1"
        let end = CursorPos { row: 2, col: 4 }; // "meta"
        assert_eq!(extract_range(&lines, start, end), "v1\nkind: Secret\nmeta");
        delete_range(&mut lines, start, end);
        assert_eq!(lines, vec!["apiVersion: data:", "  name: demo"]);
    }

    #[test]
    fn test_insert_multiline_at_cursor() {
        let mut lines = split_lines("apiVersion: v1\nmetadata:");
        let end = insert_at(&mut lines, CursorPos { row: 0, col: 14 }, "\nkind: Secret");
        assert_eq!(end, CursorPos { row: 1, col: 12 });
        assert_eq!(lines, vec!["apiVersion: v1", "kind: Secret", "metadata:"]);
    }

    #[test]
    fn test_word_bounds_and_word_navigation() {
        let line = "  apiVersion: apps/v1";
        assert_eq!(word_bounds_at(line, 5), (2, 12)); // "apiVersion"
        assert_eq!(&line[2..12], "apiVersion");
        assert_eq!(word_bounds_at(line, 15), (14, 18)); // "apps"

        let lines = vec![line.to_string(), "kind: Deployment".to_string()];
        let p = next_word_pos(&lines, CursorPos { row: 0, col: 0 });
        assert_eq!(p, CursorPos { row: 0, col: 12 });
        let p2 = prev_word_pos(&lines, CursorPos { row: 0, col: 12 });
        assert_eq!(p2, CursorPos { row: 0, col: 2 });
    }
}
