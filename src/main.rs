use eframe::egui::{self};

use std::io::BufRead;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, TryRecvError};

#[derive(Clone, Copy, Default, PartialEq, Debug)]
struct Cursor {
    line: usize,
    column: usize,
}

#[derive(Default)]
struct Viewport {
    first_line: usize,
    visible_lines: usize,
}

struct FileBuffer {
    lines: Vec<String>,
    eof: bool,
}

impl FileBuffer {
    fn new() -> Self {
        Self {
            lines: Vec::new(),
            eof: false,
        }
    }
}

#[derive(PartialEq, Clone, Copy)]
enum Route {
    Editor,
    Settings,
}

struct Settings {
    text_color: egui::Color32,
    text_size: f32,
    tab_size: usize,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            text_color: egui::Color32::from_gray(220),
            text_size: 14.0,
            tab_size: 4,
        }
    }
}

#[derive(PartialEq, Clone, Copy, Debug)]
enum Mode {
    Normal,
    Insert,
    Visual,
}

#[derive(Clone, Copy)]
enum Motion {
    Left,
    Right,
    Up,
    Down,
    WordForward,
    WordBackward,
    WordEnd,
    LineStart,
    LineEnd,
    FileStart,
    FileEnd,
}

struct VimState {
    mode: Mode,
    pending_count: usize,
    pending_op: Option<(char, usize)>,
    pending_g: bool,
    register: String,
    register_linewise: bool,
    visual_anchor: Cursor,
}

impl Default for VimState {
    fn default() -> Self {
        Self {
            mode: Mode::Normal,
            pending_count: 0,
            pending_op: None,
            pending_g: false,
            register: String::new(),
            register_linewise: false,
            visual_anchor: Cursor::default(),
        }
    }
}

impl VimState {
    /// Consume and return the accumulated count prefix (defaulting to 1).
    fn take_count(&mut self) -> usize {
        let count = self.pending_count;
        self.pending_count = 0;
        count.max(1)
    }

    fn clear_pending(&mut self) {
        self.pending_count = 0;
        self.pending_op = None;
        self.pending_g = false;
    }
}

enum KeyFire {
    None,
    Initial,
    Repeat,
}

/// Tracks held-key timing so repeatable actions (motions, backspace/delete)
/// fire once on press, then repeat with an interval that accelerates from
/// `START_INTERVAL` down to a `MIN_INTERVAL` cap the longer the key is held,
/// independent of the OS's own (fixed-rate) key-repeat.
struct KeyRepeater {
    states: std::collections::HashMap<egui::Key, (f64, f64)>,
}

impl KeyRepeater {
    const INITIAL_DELAY: f64 = 0.35;
    const START_INTERVAL: f64 = 0.09;
    const MIN_INTERVAL: f64 = 0.02;
    const RAMP_DURATION: f64 = 1.2;

    fn new() -> Self {
        Self {
            states: Default::default(),
        }
    }

    fn tick(&mut self, key: egui::Key, down: bool, now: f64) -> KeyFire {
        if !down {
            self.states.remove(&key);
            return KeyFire::None;
        }

        match self.states.get_mut(&key) {
            None => {
                self.states.insert(key, (now, now));
                KeyFire::Initial
            }
            Some((held_since, last_fire)) => {
                let held_for = now - *held_since;
                if held_for < Self::INITIAL_DELAY {
                    return KeyFire::None;
                }
                let ramp_t = ((held_for - Self::INITIAL_DELAY) / Self::RAMP_DURATION).clamp(0.0, 1.0);
                let interval = Self::START_INTERVAL + (Self::MIN_INTERVAL - Self::START_INTERVAL) * ramp_t;
                if now - *last_fire >= interval {
                    *last_fire = now;
                    KeyFire::Repeat
                } else {
                    KeyFire::None
                }
            }
        }
    }
}

pub struct Editor {
    buffer: FileBuffer,
    viewport: Viewport,
    cursor: Cursor,
    settings: Settings,
    route: Route,
    vim: VimState,
    key_repeater: KeyRepeater,

    current_path: Option<PathBuf>,
    file_rx: Option<Receiver<String>>,
}

impl Default for Editor {
    fn default() -> Self {
        Self {
            buffer: FileBuffer::new(),
            viewport: Viewport {
                first_line: 0,
                visible_lines: 0,
            },
            cursor: Cursor::default(),
            settings: Settings::default(),
            route: Route::Editor,
            vim: VimState::default(),
            key_repeater: KeyRepeater::new(),
            current_path: None,
            file_rx: None,
        }
    }
}

impl Editor {
    pub fn name() -> &'static str {
        "Minimal Editor"
    }

    const REPEAT_KEYS: [egui::Key; 11] = [
        egui::Key::ArrowUp,
        egui::Key::ArrowDown,
        egui::Key::ArrowLeft,
        egui::Key::ArrowRight,
        egui::Key::H,
        egui::Key::J,
        egui::Key::K,
        egui::Key::L,
        egui::Key::Backspace,
        egui::Key::Delete,
        egui::Key::X,
    ];

    fn poll_file_loader(&mut self) {
        if let Some(rx) = &self.file_rx {
            loop {
                match rx.try_recv() {
                    Ok(line) => self.buffer.lines.push(line),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        self.buffer.eof = true;
                        self.file_rx = None;
                        break;
                    }
                }
            }
        }
    }

    /// Open a native file picker and, if the user selects a file, load it.
    fn open_file_dialog(&mut self) {
        if let Some(path) = rfd::FileDialog::new().pick_file() {
            self.load_file(path);
        }
    }

    /// Flush the current buffer and stream the given file's lines in through a channel.
    ///
    /// Reading happens on a background thread so a large file doesn't block the UI;
    /// `poll_file_loader` drains the channel each frame as lines arrive.
    fn load_file(&mut self, path: PathBuf) {
        self.buffer = FileBuffer::new();
        self.cursor = Cursor::default();
        self.viewport = Viewport::default();
        self.vim = VimState::default();
        self.current_path = Some(path.clone());

        let (tx, rx) = mpsc::channel();
        self.file_rx = Some(rx);

        std::thread::spawn(move || {
            let Ok(file) = std::fs::File::open(&path) else {
                return;
            };
            for line in std::io::BufReader::new(file).lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
    }

    /// Save the buffer to the current file, prompting for a path if none is set yet.
    fn save_file(&mut self) {
        let path = match self.current_path.clone() {
            Some(path) => path,
            None => match rfd::FileDialog::new().save_file() {
                Some(path) => path,
                None => return,
            },
        };

        if std::fs::write(&path, self.buffer.lines.join("\n")).is_ok() {
            self.current_path = Some(path);
        }
    }
}

/// `Cursor::column` (and all vim motions/operators) count in *characters*, not bytes,
/// so multi-byte UTF-8 text doesn't panic or misalign the cursor. These convert between
/// that char-index and the byte index `String`'s own API needs.
fn char_to_byte(s: &str, char_idx: usize) -> usize {
    s.char_indices()
        .nth(char_idx)
        .map(|(b, _)| b)
        .unwrap_or(s.len())
}

fn char_count(s: &str) -> usize {
    s.chars().count()
}

// ---------- Cursor / buffer helpers ----------
impl Editor {
    fn ensure_line(&mut self) {
        if self.buffer.lines.is_empty() {
            self.buffer.lines.push(String::new());
        }
    }

    /// Length of the line in characters (not bytes).
    fn line_len(&self, line: usize) -> usize {
        char_count(&self.buffer.lines[line])
    }

    /// Insert `ch` at the given char index within `line`.
    fn insert_char(&mut self, line: usize, char_idx: usize, ch: char) {
        let byte_idx = char_to_byte(&self.buffer.lines[line], char_idx);
        self.buffer.lines[line].insert(byte_idx, ch);
    }

    /// Remove and return the char at the given char index within `line`.
    fn remove_char(&mut self, line: usize, char_idx: usize) -> char {
        let byte_idx = char_to_byte(&self.buffer.lines[line], char_idx);
        self.buffer.lines[line].remove(byte_idx)
    }

    /// Byte range in `line` corresponding to the char range `[a, b)`.
    fn byte_range(&self, line: usize, a: usize, b: usize) -> std::ops::Range<usize> {
        let s = &self.buffer.lines[line];
        char_to_byte(s, a)..char_to_byte(s, b)
    }

    fn last_line(&self) -> usize {
        self.buffer.lines.len().saturating_sub(1)
    }

    /// Clamp column to the line length (Insert-mode semantics: the cursor may
    /// sit one past the last character, ready to append).
    fn clamp_cursor(&mut self) {
        let len = self.line_len(self.cursor.line);
        self.cursor.column = self.cursor.column.min(len);
    }

    /// Clamp column to the last character's index (Normal/Visual-mode
    /// semantics: the cursor always sits on a character, never past it).
    fn clamp_cursor_normal(&mut self) {
        let len = self.line_len(self.cursor.line);
        self.cursor.column = self.cursor.column.min(len.saturating_sub(1));
    }
}

// ---------- Arrow-key movement (used in all modes; wraps at line boundaries) ----------
impl Editor {
    fn arrow_up(&mut self) {
        self.cursor.line = self.cursor.line.saturating_sub(1);
        self.clamp_cursor();
    }

    fn arrow_down(&mut self) {
        self.cursor.line = (self.cursor.line + 1).min(self.last_line());
        self.clamp_cursor();
    }

    fn arrow_left(&mut self) {
        if self.cursor.column == 0 && self.cursor.line > 0 {
            self.cursor.line -= 1;
            self.cursor.column = self.line_len(self.cursor.line);
        } else {
            self.cursor.column = self.cursor.column.saturating_sub(1);
        }
    }

    fn arrow_right(&mut self) {
        let line_len = self.line_len(self.cursor.line);
        if self.cursor.column >= line_len && self.cursor.line < self.last_line() {
            self.cursor.line += 1;
            self.cursor.column = 0;
        } else {
            self.cursor.column = (self.cursor.column + 1).min(line_len);
        }
    }
}

// ---------- Vim motions (h/l don't cross lines; j/k and word/line/file motions) ----------
impl Editor {
    fn vim_left(&mut self) {
        if self.cursor.column > 0 {
            self.cursor.column -= 1;
        }
    }

    fn vim_right(&mut self) {
        let max = self.line_len(self.cursor.line).saturating_sub(1);
        if self.cursor.column < max {
            self.cursor.column += 1;
        }
    }

    fn vim_up(&mut self) {
        if self.cursor.line > 0 {
            self.cursor.line -= 1;
            self.clamp_cursor_normal();
        }
    }

    fn vim_down(&mut self) {
        if self.cursor.line < self.last_line() {
            self.cursor.line += 1;
            self.clamp_cursor_normal();
        }
    }

    fn line_start(&mut self) {
        self.cursor.column = 0;
    }

    fn line_end(&mut self) {
        let len = self.line_len(self.cursor.line);
        self.cursor.column = if self.vim.mode == Mode::Insert {
            len
        } else {
            len.saturating_sub(1)
        };
    }

    fn file_start(&mut self) {
        self.cursor.line = 0;
        self.cursor.column = 0;
    }

    fn file_end(&mut self) {
        self.cursor.line = self.last_line();
        self.clamp_cursor_normal();
    }

    fn classify(c: char) -> u8 {
        if c.is_whitespace() {
            0
        } else if c.is_alphanumeric() || c == '_' {
            1
        } else {
            2
        }
    }

    fn skip_leading_whitespace(&mut self) {
        let chars: Vec<char> = self.buffer.lines[self.cursor.line].chars().collect();
        let mut j = 0;
        while j < chars.len() && chars[j].is_whitespace() {
            j += 1;
        }
        self.cursor.column = j;
    }

    fn word_forward_once(&mut self) {
        let line_idx = self.cursor.line;
        let chars: Vec<char> = self.buffer.lines[line_idx].chars().collect();
        let len = chars.len();
        let mut i = self.cursor.column.min(len);

        if i < len {
            let start_class = Self::classify(chars[i]);
            if start_class != 0 {
                while i < len && Self::classify(chars[i]) == start_class {
                    i += 1;
                }
            }
        }
        while i < len && Self::classify(chars[i]) == 0 {
            i += 1;
        }

        if i >= len {
            if line_idx < self.last_line() {
                self.cursor.line += 1;
                self.skip_leading_whitespace();
            } else {
                self.cursor.column = len;
                self.clamp_cursor_normal();
            }
        } else {
            self.cursor.column = i;
        }
    }

    fn word_backward_once(&mut self) {
        if self.cursor.column == 0 {
            if self.cursor.line > 0 {
                self.cursor.line -= 1;
                self.cursor.column = self.line_len(self.cursor.line);
            } else {
                return;
            }
        }

        let chars: Vec<char> = self.buffer.lines[self.cursor.line].chars().collect();
        let mut i = self.cursor.column;
        while i > 0 && Self::classify(chars[i - 1]) == 0 {
            i -= 1;
        }
        if i > 0 {
            let class = Self::classify(chars[i - 1]);
            while i > 0 && Self::classify(chars[i - 1]) == class {
                i -= 1;
            }
        }
        self.cursor.column = i;
        self.clamp_cursor_normal();
    }

    fn word_end_once(&mut self) {
        let chars: Vec<char> = self.buffer.lines[self.cursor.line].chars().collect();
        let len = chars.len();
        if len == 0 {
            return;
        }
        let mut i = (self.cursor.column + 1).min(len - 1);
        while i < len && Self::classify(chars[i]) == 0 {
            i += 1;
        }
        if i < len {
            let class = Self::classify(chars[i]);
            while i + 1 < len && Self::classify(chars[i + 1]) == class {
                i += 1;
            }
        }
        self.cursor.column = i.min(len.saturating_sub(1));
    }

    fn apply_motion(&mut self, motion: Motion) {
        match motion {
            Motion::Left => self.vim_left(),
            Motion::Right => self.vim_right(),
            Motion::Up => self.vim_up(),
            Motion::Down => self.vim_down(),
            Motion::WordForward => self.word_forward_once(),
            Motion::WordBackward => self.word_backward_once(),
            Motion::WordEnd => self.word_end_once(),
            Motion::LineStart => self.line_start(),
            Motion::LineEnd => self.line_end(),
            Motion::FileStart => self.file_start(),
            Motion::FileEnd => self.file_end(),
        }
    }

    fn char_to_motion(ch: char) -> Option<Motion> {
        Some(match ch {
            'h' => Motion::Left,
            'l' => Motion::Right,
            'j' => Motion::Down,
            'k' => Motion::Up,
            'w' => Motion::WordForward,
            'b' => Motion::WordBackward,
            'e' => Motion::WordEnd,
            '0' => Motion::LineStart,
            '$' => Motion::LineEnd,
            'G' => Motion::FileEnd,
            _ => return None,
        })
    }
}

// ---------- Mode transitions ----------
impl Editor {
    fn enter_insert_mode(&mut self) {
        self.vim.mode = Mode::Insert;
        self.vim.clear_pending();
    }

    fn enter_visual_mode(&mut self) {
        self.vim.mode = Mode::Visual;
        self.vim.visual_anchor = self.cursor;
        self.vim.clear_pending();
    }

    fn enter_normal_mode(&mut self) {
        if self.vim.mode == Mode::Insert && self.cursor.column > 0 {
            self.cursor.column -= 1;
        }
        self.vim.mode = Mode::Normal;
        self.vim.clear_pending();
        self.clamp_cursor_normal();
    }

    fn handle_escape(&mut self) {
        match self.vim.mode {
            Mode::Insert => self.enter_normal_mode(),
            Mode::Visual | Mode::Normal => {
                self.vim.mode = Mode::Normal;
                self.vim.clear_pending();
            }
        }
    }
}

// ---------- Operators: delete / yank / change over a motion or line range ----------
impl Editor {
    fn apply_linewise_operator(&mut self, op: char, count: usize) {
        let start = self.cursor.line;
        let end = (start + count - 1).min(self.last_line());
        let text = self.buffer.lines[start..=end].join("\n");
        self.vim.register = text;
        self.vim.register_linewise = true;

        if op == 'y' {
            return;
        }

        self.buffer.lines.drain(start..=end);
        self.cursor.line = start.min(self.buffer.lines.len());

        if op == 'c' {
            let insert_at = self.cursor.line.min(self.buffer.lines.len());
            self.buffer.lines.insert(insert_at, String::new());
            self.cursor.line = insert_at;
            self.cursor.column = 0;
            self.enter_insert_mode();
        } else {
            self.ensure_line();
            self.cursor.line = self.cursor.line.min(self.last_line());
            self.cursor.column = 0;
            self.clamp_cursor_normal();
        }
    }

    fn apply_operator_range(&mut self, op: char, a: Cursor, b: Cursor) {
        let (lo, hi) = if (a.line, a.column) <= (b.line, b.column) {
            (a, b)
        } else {
            (b, a)
        };

        if lo.line == hi.line {
            let range = self.byte_range(lo.line, lo.column, hi.column);
            let text = self.buffer.lines[lo.line][range.clone()].to_string();
            self.vim.register = text.clone();
            self.vim.register_linewise = false;

            if op == 'y' {
                self.cursor = lo;
                return;
            }

            self.buffer.lines[lo.line].replace_range(range, "");
            self.cursor = lo;
            self.clamp_cursor();
            if op == 'c' {
                self.enter_insert_mode();
            } else {
                self.clamp_cursor_normal();
            }
        } else {
            let lo_byte = char_to_byte(&self.buffer.lines[lo.line], lo.column);
            let hi_byte = char_to_byte(&self.buffer.lines[hi.line], hi.column);

            let mut text = String::new();
            text.push_str(&self.buffer.lines[lo.line][lo_byte..]);
            text.push('\n');
            for line in &self.buffer.lines[lo.line + 1..hi.line] {
                text.push_str(line);
                text.push('\n');
            }
            text.push_str(&self.buffer.lines[hi.line][..hi_byte]);
            self.vim.register = text;
            self.vim.register_linewise = false;

            if op == 'y' {
                self.cursor = lo;
                return;
            }

            let hi_suffix = self.buffer.lines[hi.line][hi_byte..].to_string();
            let lo_prefix = self.buffer.lines[lo.line][..lo_byte].to_string();
            self.buffer.lines.drain(lo.line..=hi.line);
            self.buffer.lines.insert(lo.line, format!("{lo_prefix}{hi_suffix}"));
            self.cursor = lo;
            self.clamp_cursor();
            if op == 'c' {
                self.enter_insert_mode();
            } else {
                self.clamp_cursor_normal();
            }
        }
    }

    fn apply_operator_motion(&mut self, op: char, motion: Motion, count: usize) {
        let before = self.cursor;
        for _ in 0..count {
            self.apply_motion(motion);
        }
        let mut after = self.cursor;

        // j/k/gg/G are linewise motions in real vim: the whole line range moves, not a char span.
        if matches!(
            motion,
            Motion::Up | Motion::Down | Motion::FileStart | Motion::FileEnd
        ) {
            let start = before.line.min(after.line);
            let end = before.line.max(after.line);
            self.cursor.line = start;
            self.apply_linewise_operator(op, end - start + 1);
            return;
        }

        // $ and e are inclusive motions in real vim: the character under the
        // resulting cursor is part of the range (unlike h/l/w/0, which are exclusive).
        if matches!(motion, Motion::LineEnd | Motion::WordEnd) {
            let len = self.line_len(after.line);
            after.column = (after.column + 1).min(len);
        }

        self.apply_operator_range(op, before, after);
    }

    fn delete_char_forward_into_register(&mut self) {
        let len = self.line_len(self.cursor.line);
        if self.cursor.column < len {
            let ch = self.remove_char(self.cursor.line, self.cursor.column);
            self.vim.register = ch.to_string();
            self.vim.register_linewise = false;
            self.clamp_cursor_normal();
        }
    }

    fn delete_char_backward_into_register(&mut self) {
        if self.cursor.column > 0 {
            let ch = self.remove_char(self.cursor.line, self.cursor.column - 1);
            self.cursor.column -= 1;
            self.vim.register = ch.to_string();
            self.vim.register_linewise = false;
        }
    }

    fn paste_after(&mut self) {
        if self.vim.register.is_empty() {
            return;
        }
        if self.vim.register_linewise {
            let register = self.vim.register.clone();
            let at = self.cursor.line + 1;
            for (i, line) in register.split('\n').enumerate() {
                self.buffer.lines.insert(at + i, line.to_string());
            }
            self.cursor.line = at;
            self.cursor.column = 0;
        } else {
            let len = self.line_len(self.cursor.line);
            let insert_at = (self.cursor.column + 1).min(len);
            let register = self.vim.register.clone();
            let byte_idx = char_to_byte(&self.buffer.lines[self.cursor.line], insert_at);
            self.buffer.lines[self.cursor.line].insert_str(byte_idx, &register);
            self.cursor.column = insert_at + char_count(&register).saturating_sub(1);
            self.clamp_cursor_normal();
        }
    }

    fn paste_before(&mut self) {
        if self.vim.register.is_empty() {
            return;
        }
        if self.vim.register_linewise {
            let register = self.vim.register.clone();
            let at = self.cursor.line;
            for (i, line) in register.split('\n').enumerate() {
                self.buffer.lines.insert(at + i, line.to_string());
            }
            self.cursor.column = 0;
        } else {
            let insert_at = self.cursor.column;
            let register = self.vim.register.clone();
            let byte_idx = char_to_byte(&self.buffer.lines[self.cursor.line], insert_at);
            self.buffer.lines[self.cursor.line].insert_str(byte_idx, &register);
            self.cursor.column = insert_at + char_count(&register).saturating_sub(1);
            self.clamp_cursor_normal();
        }
    }

    fn open_line_below(&mut self) {
        self.buffer.lines.insert(self.cursor.line + 1, String::new());
        self.cursor.line += 1;
        self.cursor.column = 0;
        self.enter_insert_mode();
    }

    fn open_line_above(&mut self) {
        self.buffer.lines.insert(self.cursor.line, String::new());
        self.cursor.column = 0;
        self.enter_insert_mode();
    }
}

// ---------- Normal / Visual command dispatch (driven by Event::Text chars) ----------
impl Editor {
    fn handle_normal_char(&mut self, ch: char) {
        if ch.is_ascii_digit() && !(ch == '0' && self.vim.pending_count == 0) {
            let d = ch.to_digit(10).unwrap() as usize;
            self.vim.pending_count = self.vim.pending_count * 10 + d;
            return;
        }

        if self.vim.pending_g {
            self.vim.pending_g = false;
            self.vim.pending_op = None;
            if ch == 'g' {
                self.vim.take_count();
                self.apply_motion(Motion::FileStart);
            }
            return;
        }

        if ch == 'g' {
            self.vim.pending_g = true;
            return;
        }

        if let Some((op, count)) = self.vim.pending_op {
            self.vim.pending_op = None;
            self.vim.pending_count = 0;
            let doubled = matches!((op, ch), ('d', 'd') | ('y', 'y') | ('c', 'c'));
            if doubled {
                self.apply_linewise_operator(op, count);
            } else if let Some(motion) = Self::char_to_motion(ch) {
                self.apply_operator_motion(op, motion, count);
            }
            return;
        }

        let count = self.vim.take_count();

        if let Some(motion) = Self::char_to_motion(ch) {
            // h/j/k/l are driven exclusively by the KeyRepeater (see fire_repeatable) so
            // they get accelerating auto-repeat; skip them here to avoid double-firing.
            if !matches!(ch, 'h' | 'j' | 'k' | 'l') {
                for _ in 0..count {
                    self.apply_motion(motion);
                }
            }
            return;
        }

        match ch {
            'i' => self.enter_insert_mode(),
            'a' => {
                let len = self.line_len(self.cursor.line);
                self.cursor.column = (self.cursor.column + 1).min(len);
                self.enter_insert_mode();
            }
            'A' => {
                self.cursor.column = self.line_len(self.cursor.line);
                self.enter_insert_mode();
            }
            'I' => {
                self.cursor.column = 0;
                self.enter_insert_mode();
            }
            'o' => self.open_line_below(),
            'O' => self.open_line_above(),
            'v' => self.enter_visual_mode(),
            'x' => {
                for _ in 0..count {
                    self.delete_char_forward_into_register();
                }
            }
            'X' => {
                for _ in 0..count {
                    self.delete_char_backward_into_register();
                }
            }
            'd' => self.vim.pending_op = Some(('d', count)),
            'y' => self.vim.pending_op = Some(('y', count)),
            'c' => self.vim.pending_op = Some(('c', count)),
            'p' => self.paste_after(),
            'P' => self.paste_before(),
            _ => {}
        }
    }

    fn visual_operate(&mut self, op: char) {
        let anchor = self.vim.visual_anchor;
        let cursor = self.cursor;
        let (lo, hi) = if (anchor.line, anchor.column) <= (cursor.line, cursor.column) {
            (anchor, cursor)
        } else {
            (cursor, anchor)
        };
        let hi_inclusive = Cursor {
            line: hi.line,
            column: (hi.column + 1).min(self.line_len(hi.line)),
        };
        self.apply_operator_range(op, lo, hi_inclusive);
        if self.vim.mode == Mode::Visual {
            self.vim.mode = Mode::Normal;
        }
    }

    fn handle_visual_char(&mut self, ch: char) {
        if ch.is_ascii_digit() && !(ch == '0' && self.vim.pending_count == 0) {
            let d = ch.to_digit(10).unwrap() as usize;
            self.vim.pending_count = self.vim.pending_count * 10 + d;
            return;
        }

        if self.vim.pending_g {
            self.vim.pending_g = false;
            if ch == 'g' {
                self.vim.take_count();
                self.apply_motion(Motion::FileStart);
            }
            return;
        }

        if ch == 'g' {
            self.vim.pending_g = true;
            return;
        }

        let count = self.vim.take_count();

        if let Some(motion) = Self::char_to_motion(ch) {
            if !matches!(ch, 'h' | 'j' | 'k' | 'l') {
                for _ in 0..count {
                    self.apply_motion(motion);
                }
            }
            return;
        }

        match ch {
            'd' | 'x' => self.visual_operate('d'),
            'y' => self.visual_operate('y'),
            'c' => self.visual_operate('c'),
            _ => {}
        }
    }

    fn handle_normal_events(&mut self, events: &[egui::Event]) {
        for event in events {
            if let egui::Event::Text(text) = event {
                for ch in text.chars() {
                    self.handle_normal_char(ch);
                }
            }
        }
    }

    fn handle_visual_events(&mut self, events: &[egui::Event]) {
        for event in events {
            if let egui::Event::Text(text) = event {
                for ch in text.chars() {
                    self.handle_visual_char(ch);
                }
            }
        }
    }
}

// ---------- Insert mode ----------
impl Editor {
    fn backspace_once(&mut self) {
        if self.cursor.column > 0 {
            self.remove_char(self.cursor.line, self.cursor.column - 1);
            self.cursor.column -= 1;
        } else if self.cursor.line > 0 {
            let current_line = self.buffer.lines.remove(self.cursor.line);
            self.cursor.line -= 1;
            self.cursor.column = self.line_len(self.cursor.line);
            self.buffer.lines[self.cursor.line].push_str(&current_line);
        }
    }

    fn delete_once(&mut self) {
        let len = self.line_len(self.cursor.line);
        if self.cursor.column < len {
            self.remove_char(self.cursor.line, self.cursor.column);
        } else if self.cursor.line < self.last_line() {
            let next_line = self.buffer.lines.remove(self.cursor.line + 1);
            self.buffer.lines[self.cursor.line].push_str(&next_line);
        }
    }

    fn handle_insert_events(&mut self, events: &[egui::Event]) {
        for event in events {
            match event {
                egui::Event::Key {
                    key: egui::Key::Enter,
                    pressed: true,
                    ..
                } => {
                    let byte_idx =
                        char_to_byte(&self.buffer.lines[self.cursor.line], self.cursor.column);
                    let current_line = &self.buffer.lines[self.cursor.line];
                    let remainder = current_line[byte_idx..].to_string();
                    self.buffer.lines[self.cursor.line].truncate(byte_idx);
                    self.buffer.lines.insert(self.cursor.line + 1, remainder);
                    self.cursor.line += 1;
                    self.cursor.column = 0;
                }
                egui::Event::Key {
                    key: egui::Key::Tab,
                    pressed: true,
                    ..
                } => {
                    for _ in 0..self.settings.tab_size.max(1) {
                        self.insert_char(self.cursor.line, self.cursor.column, ' ');
                        self.cursor.column += 1;
                    }
                }
                egui::Event::Text(text) => {
                    for ch in text.chars() {
                        self.insert_char(self.cursor.line, self.cursor.column, ch);
                        self.cursor.column += 1;
                    }
                }
                _ => {}
            }
        }
    }
}

// ---------- Held-key acceleration + top-level keyboard dispatch ----------
impl Editor {
    /// Dispatches a fire from the `KeyRepeater`: `is_initial` is true for the very
    /// first press (which consumes any pending count prefix), false for accelerated
    /// repeats while the key stays held (which always act once).
    fn fire_repeatable(&mut self, key: egui::Key, is_initial: bool) {
        if self.vim.pending_op.is_some() && matches!(key, egui::Key::H | egui::Key::J | egui::Key::K | egui::Key::L) {
            // Let the Event::Text-driven operator+motion path (e.g. "dh") handle this
            // exclusively; don't also move the cursor here.
            return;
        }

        let count = if is_initial { self.vim.take_count() } else { 1 };

        match key {
            egui::Key::ArrowLeft => {
                for _ in 0..count {
                    self.arrow_left();
                }
            }
            egui::Key::ArrowRight => {
                for _ in 0..count {
                    self.arrow_right();
                }
            }
            egui::Key::ArrowUp => {
                for _ in 0..count {
                    self.arrow_up();
                }
            }
            egui::Key::ArrowDown => {
                for _ in 0..count {
                    self.arrow_down();
                }
            }
            egui::Key::H if self.vim.mode != Mode::Insert => {
                for _ in 0..count {
                    self.apply_motion(Motion::Left);
                }
            }
            egui::Key::L if self.vim.mode != Mode::Insert => {
                for _ in 0..count {
                    self.apply_motion(Motion::Right);
                }
            }
            egui::Key::J if self.vim.mode != Mode::Insert => {
                for _ in 0..count {
                    self.apply_motion(Motion::Down);
                }
            }
            egui::Key::K if self.vim.mode != Mode::Insert => {
                for _ in 0..count {
                    self.apply_motion(Motion::Up);
                }
            }
            egui::Key::Backspace if self.vim.mode == Mode::Insert => {
                for _ in 0..count {
                    self.backspace_once();
                }
            }
            egui::Key::Delete if self.vim.mode == Mode::Insert => {
                for _ in 0..count {
                    self.delete_once();
                }
            }
            egui::Key::X if self.vim.mode == Mode::Normal => {
                for _ in 0..count {
                    self.delete_char_forward_into_register();
                }
            }
            _ => {}
        }
    }

    fn handle_keyboard(&mut self, ctx: &egui::Context) {
        self.ensure_line();

        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.handle_escape();
        }

        let now = ctx.input(|i| i.time);
        let downs = ctx.input(|i| Self::REPEAT_KEYS.map(|k| i.key_down(k)));
        let mut any_down = false;
        for (key, down) in Self::REPEAT_KEYS.into_iter().zip(downs) {
            any_down |= down;
            match self.key_repeater.tick(key, down, now) {
                KeyFire::Initial => self.fire_repeatable(key, true),
                KeyFire::Repeat => self.fire_repeatable(key, false),
                KeyFire::None => {}
            }
        }
        if any_down {
            // Keep repainting while a key is held so our own acceleration timer
            // (not the OS's fixed-rate repeat) drives the pace.
            ctx.request_repaint();
        }

        ctx.input(|i| match self.vim.mode {
            Mode::Insert => self.handle_insert_events(&i.events),
            Mode::Normal => self.handle_normal_events(&i.events),
            Mode::Visual => self.handle_visual_events(&i.events),
        });
    }

    // ---------- Viewport ----------
    fn update_viewport(&mut self) {
        if self.cursor.line < self.viewport.first_line {
            self.viewport.first_line = self.cursor.line;
        }

        let bottom = self.viewport.first_line + self.viewport.visible_lines;
        if self.cursor.line >= bottom {
            self.viewport.first_line = self
                .cursor
                .line
                .saturating_sub(self.viewport.visible_lines.saturating_sub(1));
        }
    }

    fn selection_range(&self) -> Option<(Cursor, Cursor)> {
        if self.vim.mode != Mode::Visual {
            return None;
        }
        let a = self.vim.visual_anchor;
        let b = self.cursor;
        Some(if (a.line, a.column) <= (b.line, b.column) {
            (a, b)
        } else {
            (b, a)
        })
    }

    fn render_text(&self, ui: &mut egui::Ui, _: &egui::Context) {
        let start = self.viewport.first_line;
        let end = (start + self.viewport.visible_lines).min(self.buffer.lines.len());

        let font_id = egui::FontId::monospace(self.settings.text_size);
        let text_color = self.settings.text_color;
        let selection = self.selection_range();

        for (i, line) in self.buffer.lines[start..end].iter().enumerate() {
            let row = start + i;

            let galley = ui
                .painter()
                .layout_no_wrap(line.to_string(), font_id.clone(), text_color);

            let (rect, _response) = ui.allocate_exact_size(galley.size(), egui::Sense::hover());

            if let Some((lo, hi)) = selection {
                if row >= lo.line && row <= hi.line {
                    let line_len = char_count(line);
                    let sel_start_col = if row == lo.line { lo.column } else { 0 };
                    let sel_end_col = if row == hi.line {
                        (hi.column + 1).min(line_len)
                    } else {
                        line_len
                    };
                    let sel_end_col = sel_end_col.max(sel_start_col);

                    let x0 = rect.left()
                        + galley
                            .pos_from_cursor(egui::text::CCursor::new(sel_start_col))
                            .min
                            .x;
                    let mut x1 = rect.left()
                        + galley
                            .pos_from_cursor(egui::text::CCursor::new(sel_end_col))
                            .min
                            .x;
                    if sel_end_col >= line_len && row != hi.line {
                        // Extend a bit past EOL so a fully-selected blank/short line is visible.
                        x1 = x1.max(x0 + font_id.size * 0.6);
                    }

                    let sel_rect = egui::Rect::from_min_max(
                        egui::pos2(x0, rect.top()),
                        egui::pos2(x1.max(x0 + 2.0), rect.bottom()),
                    );
                    ui.painter().rect_filled(
                        sel_rect,
                        0.0,
                        egui::Color32::from_rgba_unmultiplied(90, 140, 255, 80),
                    );
                }
            }

            ui.painter().galley(rect.min, galley.clone(), text_color);

            if row == self.cursor.line {
                let cursor_pos = galley.pos_from_cursor(egui::text::CCursor::new(self.cursor.column));
                let x = rect.left() + cursor_pos.min.x;

                match self.vim.mode {
                    Mode::Insert => {
                        let cursor_rect = egui::Rect::from_min_max(
                            egui::pos2(x, rect.top()),
                            egui::pos2(x + 2.0, rect.bottom()),
                        );
                        ui.painter()
                            .rect_filled(cursor_rect, 0.0, egui::Color32::LIGHT_BLUE);
                    }
                    Mode::Normal | Mode::Visual => {
                        let next_pos = galley
                            .pos_from_cursor(egui::text::CCursor::new(self.cursor.column + 1));
                        let char_width = (next_pos.min.x - cursor_pos.min.x).max(font_id.size * 0.5);
                        let cursor_rect = egui::Rect::from_min_max(
                            egui::pos2(x, rect.top()),
                            egui::pos2(x + char_width, rect.bottom()),
                        );
                        ui.painter().rect_filled(
                            cursor_rect,
                            0.0,
                            egui::Color32::from_rgba_unmultiplied(200, 200, 200, 160),
                        );
                    }
                }
            }
        }
    }

    fn render_settings(&mut self, ui: &mut egui::Ui) {
        ui.heading("Settings");
        ui.add_space(8.0);

        ui.horizontal(|ui| {
            ui.label("Text color:");
            ui.color_edit_button_srgba(&mut self.settings.text_color);
        });

        ui.horizontal(|ui| {
            ui.label("Text size:");
            ui.add(egui::Slider::new(&mut self.settings.text_size, 8.0..=48.0));
        });

        ui.horizontal(|ui| {
            ui.label("Tab size:");
            ui.add(egui::Slider::new(&mut self.settings.tab_size, 1..=8));
        });
    }
}

/// Size a menu row's buttons so they fill `row_height` instead of egui's default
/// compact menu padding (button_padding.y = 0). Must be called from inside the
/// `MenuBar`/menu-popup content closure so it runs after egui's internal style reset.
fn size_menu_row(ui: &mut egui::Ui, row_height: f32) {
    let text_height = ui.text_style_height(&egui::TextStyle::Button);
    let vertical_padding = ((row_height - text_height) / 2.0).max(0.0);
    ui.style_mut().spacing.button_padding = egui::vec2(12.0, vertical_padding);
}

impl eframe::App for Editor {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_file_loader();
        if self.route == Route::Editor {
            self.handle_keyboard(ctx);
            self.update_viewport();
        }

        egui::TopBottomPanel::top("top")
            .frame(egui::Frame::default().inner_margin(0.0))
            .show(ctx, |ui| {
                let bar_height = 32.0;

                egui::MenuBar::new().ui(ui, |ui| {
                    // MenuBar::ui() (and, below, Popup::menu()) re-apply their own `menu_style`
                    // (button_padding = (2, 0)) to `ui` right before running their content
                    // closure, so any padding set before the call gets overwritten. Set it
                    // inside the closure instead, so ours is applied last and wins.
                    size_menu_row(ui, bar_height);

                    ui.set_min_height(bar_height); // makes the bar itself claim the full height
                    ui.menu_button("File", |ui| {
                        size_menu_row(ui, bar_height);

                        if ui.button("Open").clicked() {
                            ui.close();
                            self.open_file_dialog();
                        }
                        if ui.button("Save").clicked() {
                            ui.close();
                            self.save_file();
                        }
                        if ui.button("Quit").clicked() {
                            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                    });

                    let settings_label = match self.route {
                        Route::Editor => "Settings",
                        Route::Settings => "Back",
                    };
                    if ui.button(settings_label).clicked() {
                        self.route = match self.route {
                            Route::Editor => Route::Settings,
                            Route::Settings => Route::Editor,
                        };
                    }
                });
            });

        match self.route {
            Route::Editor => {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let line_height = ui
                        .fonts_mut(|f| f.row_height(&egui::FontId::monospace(self.settings.text_size)));
                    self.viewport.visible_lines = (ui.available_height() / line_height) as usize;

                    self.render_text(ui, ctx);
                });

                egui::TopBottomPanel::bottom("bottom")
                    .frame(egui::Frame::default().inner_margin(10.0))
                    .show(ctx, |ui| {
                        let mut status = String::from(match self.vim.mode {
                            Mode::Normal => "NORMAL",
                            Mode::Insert => "INSERT",
                            Mode::Visual => "VISUAL",
                        });
                        if self.vim.pending_count > 0 {
                            status.push(' ');
                            status.push_str(&self.vim.pending_count.to_string());
                        }
                        if let Some((op, _)) = self.vim.pending_op {
                            status.push(' ');
                            status.push(op);
                        }
                        ui.label(status);
                    });
            }
            Route::Settings => {
                egui::CentralPanel::default().show(ctx, |ui| {
                    self.render_settings(ui);
                });
            }
        }
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default(),
        ..Default::default()
    };
    eframe::run_native(
        Editor::name(),
        native_options,
        Box::new(|_| Ok(Box::<Editor>::default())),
    )
    .map_err(|e| anyhow::anyhow!("{}", e))?;

    Ok(())
}
