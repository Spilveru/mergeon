//! Terminal de Mergeon sin GPUI: un proceso en una PTY, su emulación VT
//! (`alacritty_terminal`) y lo que la vista necesita para pintarla.
//!
//! - [`Terminal::spawn`] lanza el shell (o un programa) en una PTY y un hilo de
//!   E/S propio ([`pty_loop`]) que, además de alimentar a alacritty, deja ver
//!   las OSC de notificación y de prompt que alacritty ignora ([`osc`]).
//! - Los eventos llegan por un callback que corre **en el hilo de la PTY, con
//!   el terminal bloqueado**: no debe llamar a métodos de [`Terminal`]; solo
//!   reenviar (p. ej. a un canal hacia el hilo de UI).
//! - [`Terminal::snapshot`] copia la pantalla visible en filas de tramos con el
//!   mismo estilo, que es lo que pinta la vista.
//!
//! Plan completo en `native/docs/terminal.md`.

pub mod keys;
pub mod mouse;
pub mod osc;
pub mod prompts;
mod pty_loop;
mod search;
#[cfg(unix)]
mod shell_integration;

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;

use alacritty_terminal::event::{Event, EventListener, WindowSize};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Boundary, Column, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::{Config, Osc52, Term};
use alacritty_terminal::tty;
use alacritty_terminal::vte::ansi::Processor;
use anyhow::Context as _;

pub use alacritty_terminal::term::TermMode;
pub use alacritty_terminal::term::cell::Flags;
pub use alacritty_terminal::vte::ansi::{Color, CursorShape, NamedColor, Rgb};
pub use osc::{OscSignal, PromptMark};
pub use prompts::CommandStatus;
pub use search::{SearchDirection, SearchHighlight};

use crate::pty_loop::{LoopSender, Msg, PtyLoop};

/// Tamaño de la rejilla y de la celda (en píxeles, para `TIOCGWINSZ`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerminalSize {
    pub columns: u16,
    pub lines: u16,
    pub cell_width: u16,
    pub cell_height: u16,
}

impl TerminalSize {
    fn window_size(self) -> WindowSize {
        WindowSize {
            num_lines: self.lines.max(1),
            num_cols: self.columns.max(2),
            cell_width: self.cell_width.max(1),
            cell_height: self.cell_height.max(1),
        }
    }
}

impl Default for TerminalSize {
    fn default() -> Self {
        Self {
            columns: 80,
            lines: 24,
            cell_width: 8,
            cell_height: 16,
        }
    }
}

struct GridSize {
    columns: usize,
    lines: usize,
}

impl Dimensions for GridSize {
    fn total_lines(&self) -> usize {
        self.lines
    }
    fn screen_lines(&self) -> usize {
        self.lines
    }
    fn columns(&self) -> usize {
        self.columns
    }
}

impl From<TerminalSize> for GridSize {
    fn from(size: TerminalSize) -> Self {
        let window = size.window_size();
        Self {
            columns: window.num_cols as usize,
            lines: window.num_lines as usize,
        }
    }
}

#[derive(Debug, Clone)]
pub struct TerminalOptions {
    /// Programa a lanzar; `None` = el shell del usuario (login en macOS).
    pub program: Option<String>,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    /// Variables extra (se suman a `TERM`, `COLORTERM` y `TERM_PROGRAM`).
    pub env: HashMap<String, String>,
    /// Variables del proceso de Mergeon que el hijo no debe heredar.
    pub env_remove: Vec<String>,
    /// Carpeta donde dejar los scripts que hacen que bash y zsh emitan las
    /// marcas de comando (OSC 133); `None` = el shell se lanza tal cual. En
    /// Windows no hace nada.
    pub shell_integration: Option<PathBuf>,
    pub size: TerminalSize,
    /// Líneas de historial.
    pub scrollback: usize,
    /// Deja que el proceso copie al portapapeles (OSC 52). Apagado por
    /// defecto: cualquier programa (o un `cat` de un archivo hostil) podría
    /// escribir en el portapapeles sin que se note.
    pub osc52_copy: bool,
}

impl TerminalOptions {
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        Self {
            program: None,
            args: Vec::new(),
            cwd: cwd.into(),
            env: HashMap::new(),
            env_remove: Vec::new(),
            shell_integration: None,
            size: TerminalSize::default(),
            scrollback: 10_000,
            osc52_copy: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalEvent {
    /// Hay contenido nuevo que pintar.
    Wakeup,
    /// Título (OSC 0/2), ya limpio de caracteres de control.
    Title(String),
    ResetTitle,
    Bell,
    /// OSC 9 / 777.
    Notification {
        title: Option<String>,
        body: String,
    },
    /// OSC 133.
    PromptMark(PromptMark),
    /// El proceso pidió copiar texto (OSC 52). La vista decide si lo acepta.
    ClipboardStore(String),
    /// El proceso terminó (código de salida si lo hay).
    ChildExit(Option<i32>),
}

type EventSink = dyn Fn(TerminalEvent) + Send + Sync;

/// Colores por defecto que se responden a OSC 10/11 (consultas de fondo y
/// primer plano: las usan vim, Claude Code y otros para elegir tema).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DefaultColors {
    pub foreground: Rgb,
    pub background: Rgb,
}

impl Default for DefaultColors {
    fn default() -> Self {
        Self {
            foreground: Rgb {
                r: 0xe6,
                g: 0xe6,
                b: 0xe6,
            },
            background: Rgb {
                r: 0x1e,
                g: 0x1e,
                b: 0x1e,
            },
        }
    }
}

struct Shared {
    sender: OnceLock<LoopSender>,
    size: Mutex<WindowSize>,
    colors: Mutex<DefaultColors>,
    on_event: Box<EventSink>,
}

impl Shared {
    fn write(&self, bytes: impl Into<Cow<'static, [u8]>>) {
        let bytes = bytes.into();
        if bytes.is_empty() {
            return;
        }
        if let Some(sender) = self.sender.get() {
            let _ = sender.send(Msg::Input(bytes));
        }
    }
}

#[derive(Clone)]
struct Listener(Arc<Shared>);

impl EventListener for Listener {
    fn send_event(&self, event: Event) {
        let shared = &self.0;
        let emit = |event| (shared.on_event)(event);
        match event {
            Event::Wakeup => emit(TerminalEvent::Wakeup),
            Event::Title(title) => emit(TerminalEvent::Title(osc::clean_text(&title))),
            Event::ResetTitle => emit(TerminalEvent::ResetTitle),
            Event::Bell => emit(TerminalEvent::Bell),
            Event::ClipboardStore(_, text) => emit(TerminalEvent::ClipboardStore(text)),
            // Un proceso nunca lee el portapapeles (Osc52::OnlyCopy lo impide
            // también en alacritty; esto es la segunda barrera).
            Event::ClipboardLoad(..) => {}
            Event::ColorRequest(index, format) => {
                let colors = *shared.colors.lock().unwrap();
                // 256 = primer plano, 257 = fondo (NamedColor::Foreground/Background).
                let rgb = match index {
                    256 => Some(colors.foreground),
                    257 => Some(colors.background),
                    _ => None,
                };
                if let Some(rgb) = rgb {
                    shared.write(format(rgb).into_bytes());
                }
            }
            Event::PtyWrite(text) => shared.write(text.into_bytes()),
            Event::TextAreaSizeRequest(format) => {
                let size = *shared.size.lock().unwrap();
                shared.write(format(size).into_bytes());
            }
            Event::ChildExit(status) => emit(TerminalEvent::ChildExit(status.code())),
            Event::MouseCursorDirty | Event::CursorBlinkingChange | Event::Exit => {}
        }
    }
}

/// Un tramo de celdas contiguas con el mismo estilo.
#[derive(Debug, Clone, PartialEq)]
pub struct Run {
    /// Columna de la primera celda.
    pub column: usize,
    /// Celdas que ocupa (un carácter ancho ocupa dos).
    pub cells: usize,
    pub text: String,
    /// Ya con `INVERSE` aplicado.
    pub fg: Color,
    pub bg: Color,
    pub flags: Flags,
    pub selected: bool,
    /// Un solo carácter ancho (CJK, emoji): ocupa dos celdas.
    pub wide: bool,
    /// Coincide con la búsqueda en el scrollback.
    pub search: SearchHighlight,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CursorState {
    pub line: usize,
    pub column: usize,
    pub shape: CursorShape,
}

/// Pantalla visible copiada del terminal.
#[derive(Debug, Clone)]
pub struct Snapshot {
    pub columns: usize,
    pub lines: usize,
    pub rows: Vec<Vec<Run>>,
    /// `None` si está oculto o fuera de la vista (historial desplazado).
    pub cursor: Option<CursorState>,
    pub display_offset: usize,
    pub mode: TermMode,
    /// Filas visibles donde empieza un comando (OSC 133) y cómo terminó.
    pub prompts: Vec<(usize, CommandStatus)>,
}

pub struct Terminal {
    term: Arc<FairMutex<Term<Listener>>>,
    shared: Arc<Shared>,
    io_thread: Option<JoinHandle<()>>,
    pid: Option<u32>,
    search: Mutex<search::SearchState>,
    /// Copia del descriptor maestro de la PTY: dice qué grupo de procesos
    /// está en primer plano (`tcgetpgrp`).
    #[cfg(unix)]
    master: Option<std::fs::File>,
}

/// Cómo se extiende una selección hecha con el ratón.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectionKind {
    /// Arrastre: carácter a carácter.
    Simple,
    /// Doble clic: palabra.
    Word,
    /// Triple clic: líneas enteras.
    Line,
}

impl Terminal {
    /// Lanza el proceso. `on_event` corre en el hilo de la PTY con el terminal
    /// bloqueado: solo debe reenviar el evento.
    pub fn spawn(
        options: TerminalOptions,
        on_event: impl Fn(TerminalEvent) + Send + Sync + 'static,
    ) -> anyhow::Result<Self> {
        let window_size = options.size.window_size();
        let shared = Arc::new(Shared {
            sender: OnceLock::new(),
            size: Mutex::new(window_size),
            colors: Mutex::new(DefaultColors::default()),
            on_event: Box::new(on_event),
        });

        let config = Config {
            scrolling_history: options.scrollback,
            osc52: if options.osc52_copy {
                Osc52::OnlyCopy
            } else {
                Osc52::Disabled
            },
            ..Config::default()
        };
        let term = Term::new(
            config,
            &GridSize::from(options.size),
            Listener(shared.clone()),
        );
        let term = Arc::new(FairMutex::new(term));

        let mut env = options.env;
        env.entry("TERM".into())
            .or_insert_with(|| "xterm-256color".into());
        env.entry("COLORTERM".into())
            .or_insert_with(|| "truecolor".into());
        env.entry("TERM_PROGRAM".into())
            .or_insert_with(|| "Mergeon".into());
        #[cfg(unix)]
        let (program, args) = match &options.shell_integration {
            Some(dir) => {
                let (program, args) = integrated_shell(
                    dir,
                    options.program,
                    options.args,
                    &mut env,
                    &options.env_remove,
                );
                (Some(program), args)
            }
            None => (options.program, options.args),
        };
        #[cfg(not(unix))]
        let (program, args) = (options.program, options.args);
        // Lo que se pone a propósito (también la integración) no se quita.
        let env_remove: Vec<String> = options
            .env_remove
            .into_iter()
            .filter(|name| !env.contains_key(name))
            .collect();
        let shell = shell_command(program, args, &env_remove);
        #[cfg(not(unix))]
        for name in &env_remove {
            // ConPTY hereda el entorno de Mergeon y alacritty solo sabe añadir:
            // lo más cerca de quitar una variable es dejarla vacía.
            env.entry(name.clone()).or_default();
        }

        let pty_options = tty::Options {
            shell,
            working_directory: Some(options.cwd),
            drain_on_exit: true,
            env,
            #[cfg(target_os = "windows")]
            escape_args: true,
        };
        let pty = tty::new(&pty_options, window_size, 0).context("no se pudo abrir la PTY")?;
        #[cfg(unix)]
        let pid = Some(pty.child().id());
        #[cfg(not(unix))]
        let pid = None;
        #[cfg(unix)]
        let master = pty.file().try_clone().ok();

        let mut scanner = osc::OscScanner::new();
        let mut prompts = prompts::PromptTracker::default();
        let tap_shared = shared.clone();
        let tap = move |bytes: &[u8], term: &mut Term<Listener>, parser: &mut Processor| {
            let mut signals = Vec::new();
            scanner.scan_with_offsets(bytes, |end, signal| signals.push((end, signal)));
            let mut fed = 0;
            for (end, signal) in signals {
                let event = match signal {
                    OscSignal::Notification { title, body } => {
                        TerminalEvent::Notification { title, body }
                    }
                    OscSignal::PromptMark(mark) => {
                        // Lo anterior a la marca pasa antes por alacritty: así
                        // el cursor está donde el shell la emitió.
                        parser.advance(term, &bytes[fed..end]);
                        fed = end;
                        prompts.apply(term, mark);
                        TerminalEvent::PromptMark(mark)
                    }
                };
                (tap_shared.on_event)(event);
            }
            parser.advance(term, &bytes[fed..]);
        };

        let io = PtyLoop::new(term.clone(), Listener(shared.clone()), pty, tap)
            .context("no se pudo crear el bucle de la PTY")?;
        let _ = shared.sender.set(io.sender());
        let io_thread = io.spawn().context("no se pudo lanzar el hilo de la PTY")?;

        Ok(Self {
            term,
            shared,
            io_thread: Some(io_thread),
            pid,
            search: Mutex::default(),
            #[cfg(unix)]
            master,
        })
    }

    /// Si hay un programa en primer plano distinto del shell (un `claude`,
    /// `vim`, un build…): cerrar el terminal lo mataría. `None` si no se sabe
    /// (Windows).
    pub fn has_foreground_job(&self) -> Option<bool> {
        #[cfg(unix)]
        {
            let master = self.master.as_ref()?;
            let shell = self.pid?;
            let group = rustix::termios::tcgetpgrp(master).ok()?;
            Some(group.as_raw_nonzero().get() as u32 != shell)
        }
        #[cfg(not(unix))]
        {
            None
        }
    }

    /// PID del proceso hijo (solo Unix).
    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    /// Escribe bytes en la PTY (teclado).
    pub fn write(&self, bytes: impl Into<Cow<'static, [u8]>>) {
        self.shared.write(bytes);
    }

    /// Pega texto respetando el bracketed paste si el programa lo pidió.
    pub fn paste(&self, text: &str) {
        let bracketed = self.term.lock().mode().contains(TermMode::BRACKETED_PASTE);
        if bracketed {
            // Un `ESC [201~` dentro del texto cerraría el pegado antes de tiempo.
            let clean = text.replace("\x1b[201~", "");
            self.write(format!("\x1b[200~{clean}\x1b[201~").into_bytes());
        } else {
            self.write(text.replace("\r\n", "\r").replace('\n', "\r").into_bytes());
        }
    }

    pub fn resize(&self, size: TerminalSize) {
        let window_size = size.window_size();
        {
            let mut current = self.shared.size.lock().unwrap();
            if current.num_cols == window_size.num_cols
                && current.num_lines == window_size.num_lines
                && current.cell_width == window_size.cell_width
                && current.cell_height == window_size.cell_height
            {
                return;
            }
            *current = window_size;
        }
        self.term.lock().resize(GridSize::from(size));
        if let Some(sender) = self.shared.sender.get() {
            let _ = sender.send(Msg::Resize(window_size));
        }
    }

    pub fn size(&self) -> TerminalSize {
        let size = *self.shared.size.lock().unwrap();
        TerminalSize {
            columns: size.num_cols,
            lines: size.num_lines,
            cell_width: size.cell_width,
            cell_height: size.cell_height,
        }
    }

    /// Colores que se responden a OSC 10/11; la vista los fija desde su tema.
    pub fn set_default_colors(&self, colors: DefaultColors) {
        *self.shared.colors.lock().unwrap() = colors;
    }

    /// Desplaza el historial: positivo hacia arriba (más antiguo).
    pub fn scroll(&self, lines: i32) {
        self.term.lock().scroll_display(Scroll::Delta(lines));
    }

    pub fn scroll_to_bottom(&self) {
        self.term.lock().scroll_display(Scroll::Bottom);
    }

    pub fn mode(&self) -> TermMode {
        *self.term.lock().mode()
    }

    /// Texto de una fila visible (para tests y búsquedas simples).
    pub fn line_text(&self, line: usize) -> String {
        let snapshot = self.snapshot();
        snapshot
            .rows
            .get(line)
            .map(|runs| runs.iter().map(|run| run.text.as_str()).collect::<String>())
            .unwrap_or_default()
            .trim_end()
            .to_string()
    }

    pub fn snapshot(&self) -> Snapshot {
        let term = self.term.lock();
        let content = term.renderable_content();
        let columns = term.columns();
        let lines = term.screen_lines();
        let display_offset = content.display_offset;
        let mode = content.mode;
        let selection = content.selection;
        let matches = self
            .search
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .visible_matches(&*term);
        let highlight_at = |point: Point| {
            matches
                .iter()
                .find(|(found, _)| found.contains(&point))
                .map_or(SearchHighlight::None, |(_, current)| {
                    if *current {
                        SearchHighlight::Current
                    } else {
                        SearchHighlight::Match
                    }
                })
        };

        let mut rows: Vec<Vec<Run>> = vec![Vec::new(); lines];
        let mut prompts = Vec::new();
        for indexed in content.display_iter {
            let row = indexed.point.line.0 + display_offset as i32;
            if row < 0 || row as usize >= lines {
                continue;
            }
            let cell = indexed.cell;
            if indexed.point.column.0 == 0
                && let Some(status) = prompts::status_of(cell)
            {
                prompts.push((row as usize, status));
            }
            if cell
                .flags
                .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
            {
                continue;
            }
            let (fg, bg) = if cell.flags.contains(Flags::INVERSE) {
                (cell.bg, cell.fg)
            } else {
                (cell.fg, cell.bg)
            };
            let flags = cell.flags - Flags::INVERSE - Flags::WRAPLINE;
            let selected = selection.is_some_and(|range| range.contains(indexed.point));
            let search = highlight_at(indexed.point);
            let wide = cell.flags.contains(Flags::WIDE_CHAR);
            let cells = if wide { 2 } else { 1 };
            let column = indexed.point.column.0;

            let runs = &mut rows[row as usize];
            // Un carácter ancho va en su propio tramo: la vista le da dos celdas.
            let extend = !wide
                && runs.last().is_some_and(|run| {
                    !run.wide
                        && run.fg == fg
                        && run.bg == bg
                        && run.flags == flags
                        && run.selected == selected
                        && run.search == search
                        && run.column + run.cells == column
                });
            if !extend {
                runs.push(Run {
                    column,
                    cells: 0,
                    text: String::new(),
                    fg,
                    bg,
                    flags,
                    selected,
                    wide,
                    search,
                });
            }
            let run = runs.last_mut().expect("tramo recién creado");
            run.text.push(if flags.contains(Flags::HIDDEN) {
                ' '
            } else {
                cell.c
            });
            if let Some(extra) = cell.zerowidth() {
                run.text
                    .extend(extra.iter().filter(|c| !prompts::is_marker(**c)));
            }
            run.cells += cells;
        }

        let cursor_point = content.cursor.point;
        let cursor_row = cursor_point.line.0 + display_offset as i32;
        let cursor = (content.cursor.shape != CursorShape::Hidden
            && cursor_row >= 0
            && (cursor_row as usize) < lines)
            .then_some(CursorState {
                line: cursor_row as usize,
                column: cursor_point.column.0,
                shape: content.cursor.shape,
            });

        Snapshot {
            columns,
            lines,
            rows,
            cursor,
            display_offset,
            mode,
            prompts,
        }
    }

    /// Texto seleccionado, si hay selección.
    pub fn selection_text(&self) -> Option<String> {
        self.term
            .lock()
            .selection_to_string()
            .map(|text| text.chars().filter(|c| !prompts::is_marker(*c)).collect())
    }

    /// Busca `query` en el scrollback (vacía apaga la búsqueda) y deja a la
    /// vista la coincidencia más reciente. `false` si no hay ninguna.
    pub fn set_search(&self, query: &str) -> bool {
        let mut term = self.term.lock();
        let mut search = self
            .search
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if !search.set_query(query) {
            return false;
        }
        !query.is_empty() && search.step(&mut *term, SearchDirection::Older)
    }

    /// La coincidencia siguiente (vuelve a empezar al llegar al final).
    pub fn search_step(&self, direction: SearchDirection) -> bool {
        let mut term = self.term.lock();
        let mut search = self
            .search
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        search.step(&mut *term, direction)
    }

    pub fn is_searching(&self) -> bool {
        self.search
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .is_active()
    }

    /// Desplaza la vista para que el prompt anterior (o siguiente) quede
    /// arriba. Hacia abajo, sin más prompts, vuelve al final. `false` si no se
    /// movió (sin marcas OSC 133, o en la pantalla alternativa).
    pub fn scroll_to_prompt(&self, up: bool) -> bool {
        let mut term = self.term.lock();
        if term.mode().contains(TermMode::ALT_SCREEN) {
            return false;
        }
        let before = term.grid().display_offset();
        let top = Line(-(before as i32));
        let direction = if up {
            prompts::Direction::Up
        } else {
            prompts::Direction::Down
        };
        match prompts::find(&*term, top, direction) {
            Some(line) => term.scroll_display(Scroll::Delta(top.0 - line.0)),
            None if !up => term.scroll_display(Scroll::Bottom),
            None => return false,
        }
        term.grid().display_offset() != before
    }

    pub fn has_selection(&self) -> bool {
        self.term.lock().selection.is_some()
    }

    /// Empieza una selección en la celda visible (`right_half`: el puntero
    /// está en la mitad derecha de la celda).
    pub fn start_selection(
        &self,
        line: usize,
        column: usize,
        right_half: bool,
        kind: SelectionKind,
    ) {
        let mut term = self.term.lock();
        let point = visible_point(&term, line, column);
        let ty = match kind {
            SelectionKind::Simple => SelectionType::Simple,
            SelectionKind::Word => SelectionType::Semantic,
            SelectionKind::Line => SelectionType::Lines,
        };
        term.selection = Some(Selection::new(ty, point, side(right_half)));
    }

    pub fn update_selection(&self, line: usize, column: usize, right_half: bool) {
        let mut term = self.term.lock();
        let point = visible_point(&term, line, column);
        if let Some(selection) = term.selection.as_mut() {
            selection.update(point, side(right_half));
        }
    }

    pub fn clear_selection(&self) {
        self.term.lock().selection = None;
    }

    /// El link bajo una celda visible: un hiperenlace OSC 8 o una URL escrita
    /// en la línea (`http(s)://`, `file://`).
    pub fn link_at(&self, line: usize, column: usize) -> Option<String> {
        let term = self.term.lock();
        let point = visible_point(&term, line, column);
        if point.line < term.topmost_line() || point.line > term.bottommost_line() {
            return None;
        }
        if column >= term.columns() {
            return None;
        }
        if let Some(link) = term.grid()[point].hyperlink() {
            return Some(link.uri().to_string());
        }
        // La línea lógica entera: una URL larga puede seguir en la fila de abajo.
        let start = term.line_search_left(point);
        let end = term.line_search_right(point);
        let mut text = String::new();
        let mut cursor_offset = None;
        let mut current = start;
        loop {
            let cell = &term.grid()[current];
            if !cell
                .flags
                .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
            {
                if current == point {
                    cursor_offset = Some(text.len());
                }
                text.push(cell.c);
            } else if current == point {
                cursor_offset = Some(text.len().saturating_sub(1));
            }
            if current == end {
                break;
            }
            current = current.add(&*term, Boundary::Grid, 1);
        }
        url_at(&text, cursor_offset?)
    }

    /// Envía un informe de ratón si el programa los pidió. Devuelve `false`
    /// si no hay modo ratón activo (entonces el ratón es de la vista).
    pub fn report_mouse(
        &self,
        button: mouse::MouseButton,
        action: mouse::MouseAction,
        line: usize,
        column: usize,
        mods: keys::Modifiers,
    ) -> bool {
        let mode = self.mode();
        let wants = match action {
            mouse::MouseAction::Drag => {
                mode.intersects(TermMode::MOUSE_DRAG | TermMode::MOUSE_MOTION)
            }
            _ => mode.intersects(TermMode::MOUSE_MODE),
        };
        if !wants {
            return false;
        }
        if let Some(bytes) = mouse::encode(
            button,
            action,
            line,
            column,
            mods,
            mode.contains(TermMode::SGR_MOUSE),
        ) {
            self.write(bytes);
        }
        true
    }

    /// Celda visible → punto del grid (teniendo en cuenta el historial).
    pub fn grid_point(&self, line: usize, column: usize) -> Point {
        let term = self.term.lock();
        let offset = term.grid().display_offset() as i32;
        Point::new(Line(line as i32 - offset), Column(column))
    }
}

fn visible_point(term: &Term<Listener>, line: usize, column: usize) -> Point {
    let offset = term.grid().display_offset() as i32;
    let last_column = term.columns().saturating_sub(1);
    Point::new(Line(line as i32 - offset), Column(column.min(last_column)))
}

fn side(right_half: bool) -> Side {
    if right_half { Side::Right } else { Side::Left }
}

/// El programa a lanzar. En Unix, si hay variables que quitar, va detrás de
/// `env -u …` (alacritty solo sabe añadir variables al entorno del hijo).
fn shell_command(
    program: Option<String>,
    args: Vec<String>,
    remove: &[String],
) -> Option<tty::Shell> {
    #[cfg(unix)]
    if !remove.is_empty() {
        let (program, args) = match program {
            Some(program) => (program, args),
            None => default_shell(),
        };
        let mut env_args = Vec::with_capacity(remove.len() * 2 + args.len() + 1);
        for name in remove {
            env_args.push("-u".to_string());
            env_args.push(name.clone());
        }
        env_args.push(program);
        env_args.extend(args);
        return Some(tty::Shell::new("/usr/bin/env".into(), env_args));
    }
    let _ = remove;
    program.map(|program| tty::Shell::new(program, args))
}

/// El shell con la integración puesta en `args` y `env`, si es uno de los que
/// se integran. Un fallo al escribir los scripts no impide abrir el terminal.
#[cfg(unix)]
fn integrated_shell(
    dir: &std::path::Path,
    program: Option<String>,
    args: Vec<String>,
    env: &mut HashMap<String, String>,
    env_remove: &[String],
) -> (String, Vec<String>) {
    let (program, mut args) = match program {
        Some(program) => (program, args),
        None => default_shell(),
    };
    let user_var = |name: &str| {
        env.get(name).cloned().or_else(|| {
            (!env_remove.iter().any(|removed| removed == name))
                .then(|| std::env::var(name).ok())
                .flatten()
        })
    };
    match shell_integration::prepare(dir, &program, &args, user_var) {
        Ok(Some(injection)) => {
            args.splice(0..0, injection.args);
            env.extend(injection.env);
        }
        Ok(None) => {}
        Err(error) => log::warn!("no se pudo preparar la integración del shell: {error}"),
    }
    (program, args)
}

/// El shell del usuario como shell de login (en macOS es lo que da el `PATH`
/// de Homebrew y compañía; en Linux no estorba).
#[cfg(unix)]
fn default_shell() -> (String, Vec<String>) {
    let shell = std::env::var("SHELL")
        .ok()
        .filter(|shell| !shell.is_empty())
        .unwrap_or_else(|| "/bin/sh".into());
    (shell, vec!["-l".into()])
}

/// La URL que contiene el byte `offset` de `text`, sin la puntuación que suele
/// ir pegada detrás (`.`, `,`, `)` sin pareja…).
fn url_at(text: &str, offset: usize) -> Option<String> {
    static URL: OnceLock<regex::Regex> = OnceLock::new();
    let url = URL.get_or_init(|| {
        regex::Regex::new(r#"(?:https?|file)://[^\s<>"'`{}|\\^]+"#).expect("regex de URL")
    });
    for found in url.find_iter(text) {
        let mut candidate = found.as_str();
        loop {
            let trimmed = candidate.trim_end_matches(['.', ',', ';', ':', '!', '?', '\'', '"']);
            // Un cierre sin su apertura no es de la URL: `(ver https://a.dev/x)`.
            let unbalanced_paren = trimmed.ends_with(')')
                && trimmed.matches('(').count() < trimmed.matches(')').count();
            let unbalanced_bracket = trimmed.ends_with(']') && !trimmed.contains('[');
            let trimmed = if unbalanced_paren || unbalanced_bracket {
                &trimmed[..trimmed.len() - 1]
            } else {
                trimmed
            };
            if trimmed.len() == candidate.len() {
                break;
            }
            candidate = trimmed;
        }
        let range = found.start()..found.start() + candidate.len();
        if range.contains(&offset) {
            return Some(candidate.to_string());
        }
    }
    None
}

impl Drop for Terminal {
    fn drop(&mut self) {
        if let Some(sender) = self.shared.sender.get() {
            let _ = sender.send(Msg::Shutdown);
        }
        // Soltar el hilo cierra la PTY: en Unix alacritty manda SIGHUP al hijo.
        if let Some(handle) = self.io_thread.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod url_tests {
    use super::url_at;

    #[test]
    fn finds_the_url_under_the_offset_without_trailing_punctuation() {
        let text = "ver https://github.com/Spilveru/mergeon/pull/29. y (https://a.dev/x) fin";
        let at = |needle: &str| text.find(needle).unwrap();
        assert_eq!(
            url_at(text, at("Spilveru")).as_deref(),
            Some("https://github.com/Spilveru/mergeon/pull/29")
        );
        assert_eq!(
            url_at(text, at("a.dev")).as_deref(),
            Some("https://a.dev/x")
        );
        assert_eq!(url_at(text, at("ver")), None);
        assert_eq!(url_at(text, at("fin")), None);
    }

    #[test]
    fn keeps_balanced_parentheses_and_file_urls() {
        let text = "https://en.wikipedia.org/wiki/Rust_(lenguaje) file:///tmp/a.txt";
        assert_eq!(
            url_at(text, 10).as_deref(),
            Some("https://en.wikipedia.org/wiki/Rust_(lenguaje)")
        );
        assert_eq!(
            url_at(text, text.len() - 3).as_deref(),
            Some("file:///tmp/a.txt")
        );
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    /// ConPTY de verdad: `cmd /c echo` y su código de salida.
    #[test]
    fn runs_a_program_in_conpty() {
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        let mut options = TerminalOptions::new(std::env::temp_dir());
        options.program = Some("cmd.exe".into());
        options.args = vec!["/c".into(), "echo hola-conpty & exit 4".into()];
        let terminal = Terminal::spawn(options, move |event| {
            let _ = tx.lock().unwrap().send(event);
        })
        .expect("spawn");
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut exit = None;
        while Instant::now() < deadline && exit.is_none() {
            if let Ok(TerminalEvent::ChildExit(code)) = rx.recv_timeout(Duration::from_millis(100))
            {
                exit = Some(code);
            }
        }
        assert_eq!(exit, Some(Some(4)));
        let screen: String = (0..24).map(|line| terminal.line_text(line)).collect();
        assert!(screen.contains("hola-conpty"), "pantalla: {screen:?}");
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    fn spawn_sh(script: &str) -> (Terminal, mpsc::Receiver<TerminalEvent>) {
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        let mut options = TerminalOptions::new(std::env::temp_dir());
        options.program = Some("/bin/sh".into());
        options.args = vec!["-c".into(), script.into()];
        options.size = TerminalSize {
            columns: 40,
            lines: 10,
            cell_width: 8,
            cell_height: 16,
        };
        let terminal = Terminal::spawn(options, move |event| {
            let _ = tx.lock().unwrap().send(event);
        })
        .expect("spawn");
        (terminal, rx)
    }

    fn wait_for(
        rx: &mpsc::Receiver<TerminalEvent>,
        mut pred: impl FnMut(&TerminalEvent) -> bool,
    ) -> Vec<TerminalEvent> {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut seen = Vec::new();
        while Instant::now() < deadline {
            if let Ok(event) = rx.recv_timeout(Duration::from_millis(100)) {
                let done = pred(&event);
                seen.push(event);
                if done {
                    return seen;
                }
            }
        }
        panic!("evento no llegó; vistos: {seen:?}");
    }

    #[test]
    fn runs_a_program_and_reports_its_exit() {
        let (terminal, rx) = spawn_sh("printf 'hola mergeon'; exit 3");
        wait_for(&rx, |event| matches!(event, TerminalEvent::ChildExit(_)));
        assert_eq!(terminal.line_text(0), "hola mergeon");
    }

    #[test]
    fn exit_code_is_reported() {
        let (_terminal, rx) = spawn_sh("exit 3");
        let events = wait_for(&rx, |event| matches!(event, TerminalEvent::ChildExit(_)));
        assert_eq!(events.last(), Some(&TerminalEvent::ChildExit(Some(3))));
    }

    #[test]
    fn surfaces_osc_notifications_and_titles() {
        let (_terminal, rx) = spawn_sh(
            "printf '\\033]0;mi\\033[31mtitulo\\007'; printf '\\033]9;Codex: turno terminado\\007'; sleep 0.2",
        );
        let events = wait_for(&rx, |event| {
            matches!(event, TerminalEvent::Notification { .. })
        });
        assert!(events.contains(&TerminalEvent::Notification {
            title: None,
            body: "Codex: turno terminado".into()
        }));
    }

    #[test]
    fn keyboard_input_reaches_the_process() {
        let (terminal, rx) = spawn_sh("read line; printf \"<%s>\" \"$line\"; sleep 0.2");
        terminal.write(b"abc\r".as_slice());
        wait_for(&rx, |event| matches!(event, TerminalEvent::ChildExit(_)));
        let screen: String = (0..10).map(|line| terminal.line_text(line)).collect();
        assert!(screen.contains("<abc>"), "pantalla: {screen:?}");
    }

    #[test]
    fn resize_is_seen_by_the_process() {
        let (terminal, rx) = spawn_sh("sleep 0.3; stty size");
        terminal.resize(TerminalSize {
            columns: 60,
            lines: 12,
            cell_width: 8,
            cell_height: 16,
        });
        wait_for(&rx, |event| matches!(event, TerminalEvent::ChildExit(_)));
        let screen: String = (0..12).map(|line| terminal.line_text(line)).collect();
        assert!(screen.contains("12 60"), "pantalla: {screen:?}");
    }

    #[test]
    fn snapshot_groups_styled_runs() {
        let (terminal, rx) = spawn_sh("printf 'a\\033[1;31mbc\\033[0md'");
        wait_for(&rx, |event| matches!(event, TerminalEvent::ChildExit(_)));
        let snapshot = terminal.snapshot();
        let row = &snapshot.rows[0];
        assert_eq!(row[0].text, "a");
        assert_eq!(row[1].text, "bc");
        assert!(row[1].flags.contains(Flags::BOLD));
        assert_eq!(row[1].fg, Color::Named(NamedColor::Red));
        assert!(row[2].text.starts_with('d'));
        assert_eq!(row[2].column, 3);
    }

    #[test]
    fn wide_characters_get_their_own_two_cell_run() {
        let (terminal, rx) = spawn_sh("printf 'a漢b'");
        wait_for(&rx, |event| matches!(event, TerminalEvent::ChildExit(_)));
        let row = &terminal.snapshot().rows[0];
        assert_eq!((row[0].text.as_str(), row[0].cells), ("a", 1));
        assert_eq!(
            (row[1].text.as_str(), row[1].cells, row[1].wide),
            ("漢", 2, true)
        );
        assert_eq!(row[2].column, 3);
    }

    #[test]
    fn removed_variables_do_not_reach_the_process() {
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        // Una variable del entorno de Mergeon que el hijo no debe ver.
        let mut options = TerminalOptions::new(std::env::temp_dir());
        options.program = Some("/bin/sh".into());
        options.args = vec![
            "-c".into(),
            "printf '[%s][%s]' \"${HOME:+home}\" \"${PATH+path}\"; printf '{%s}' \"${HOME+set}\""
                .into(),
        ];
        options.env_remove = vec!["HOME".into()];
        let terminal = Terminal::spawn(options, move |event| {
            let _ = tx.lock().unwrap().send(event);
        })
        .expect("spawn");
        wait_for(&rx, |event| matches!(event, TerminalEvent::ChildExit(_)));
        assert_eq!(terminal.line_text(0), "[][path]{}");
    }

    #[test]
    fn tells_a_foreground_job_from_the_bare_shell() {
        // `sh -i` queda en su prompt; con `sleep` en marcha, el grupo en
        // primer plano deja de ser el del shell.
        let (terminal, rx) = spawn_sh("exec sh -i");
        std::thread::sleep(Duration::from_millis(400));
        assert_eq!(terminal.has_foreground_job(), Some(false));
        terminal.write(b"sleep 5\r".as_slice());
        let deadline = Instant::now() + Duration::from_secs(5);
        while terminal.has_foreground_job() != Some(true) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(terminal.has_foreground_job(), Some(true));
        terminal.write(b"\x03exit\r".as_slice());
        wait_for(&rx, |event| matches!(event, TerminalEvent::ChildExit(_)));
    }

    #[test]
    fn selects_words_and_lines() {
        let (terminal, rx) = spawn_sh("printf 'uno dos-tres cuatro'");
        wait_for(&rx, |event| matches!(event, TerminalEvent::ChildExit(_)));
        terminal.start_selection(0, 5, false, SelectionKind::Word);
        assert_eq!(terminal.selection_text().as_deref(), Some("dos-tres"));
        terminal.start_selection(0, 1, false, SelectionKind::Line);
        assert_eq!(
            terminal.selection_text().as_deref().map(str::trim_end),
            Some("uno dos-tres cuatro")
        );
        terminal.start_selection(0, 0, false, SelectionKind::Simple);
        terminal.update_selection(0, 2, true);
        assert_eq!(terminal.selection_text().as_deref(), Some("uno"));
        terminal.clear_selection();
        assert!(!terminal.has_selection());
    }

    #[test]
    fn finds_links_by_text_and_by_osc_8() {
        let (terminal, rx) = spawn_sh(
            "printf 'ir a https://example.com/a. ok\\n'; printf '\\033]8;;https://mergeon.dev\\033\\\\clic\\033]8;;\\033\\\\\\n'",
        );
        wait_for(&rx, |event| matches!(event, TerminalEvent::ChildExit(_)));
        assert_eq!(
            terminal.link_at(0, 8).as_deref(),
            Some("https://example.com/a")
        );
        assert_eq!(terminal.link_at(0, 1), None);
        assert_eq!(
            terminal.link_at(1, 1).as_deref(),
            Some("https://mergeon.dev")
        );
    }

    /// Un shell con integración OSC 133: dos comandos, el primero con 30
    /// líneas de salida (fuera de la pantalla de 10) y el segundo que falla.
    const TWO_COMMANDS: &str = "printf 'p1 \\033]133;B\\007cmd1\\n\\033]133;C\\007'; \
        i=1; while [ $i -le 30 ]; do echo line$i; i=$((i+1)); done; \
        printf '\\033]133;D;0\\007\\033]133;A\\007p2 \\033]133;B\\007cmd2\\n\\033]133;C\\007boom\\n\\033]133;D;2\\007'";

    fn row_text(snapshot: &Snapshot, row: usize) -> String {
        snapshot.rows[row]
            .iter()
            .map(|run| run.text.as_str())
            .collect::<String>()
            .trim_end()
            .to_string()
    }

    #[test]
    fn prompt_marks_follow_the_content_and_record_the_exit_status() {
        let (terminal, rx) = spawn_sh(TWO_COMMANDS);
        wait_for(&rx, |event| matches!(event, TerminalEvent::ChildExit(_)));

        // El segundo prompt está a la vista y falló; las marcas no se pintan.
        let snapshot = terminal.snapshot();
        let (row, status) = snapshot.prompts[0];
        assert_eq!(row_text(&snapshot, row), "p2 cmd2");
        assert_eq!(status, CommandStatus::Failed);

        // Al anterior: queda arriba, y terminó bien.
        assert!(terminal.scroll_to_prompt(true));
        let snapshot = terminal.snapshot();
        assert_eq!(row_text(&snapshot, 0), "p1 cmd1");
        assert_eq!(
            snapshot.prompts.first(),
            Some(&(0, CommandStatus::Succeeded))
        );
        assert!(!terminal.scroll_to_prompt(true), "no hay más arriba");

        // Al siguiente y, sin más, al final.
        assert!(terminal.scroll_to_prompt(false));
        terminal.scroll_to_prompt(false);
        assert_eq!(terminal.snapshot().display_offset, 0);

        // Copiar la línea del prompt no lleva la marca.
        let snapshot = terminal.snapshot();
        let (row, _) = snapshot.prompts[0];
        terminal.start_selection(row, 0, false, SelectionKind::Line);
        assert_eq!(
            terminal.selection_text().as_deref().map(str::trim_end),
            Some("p2 cmd2")
        );
    }

    /// Un Enter en vacío no deja marca, y si el shell repinta la línea del
    /// comando (y borra la marca) al ejecutarlo, se vuelve a poner.
    #[test]
    fn only_executed_commands_keep_their_mark() {
        let (terminal, rx) = spawn_sh(
            "printf '\\033]133;A\\007p1 \\033]133;B\\007\\n'; \
             printf '\\033]133;A\\007p2 \\033]133;B\\007'; \
             printf '\\r\\033[K> cmd\\n\\033]133;C\\007out\\n\\033]133;D;0\\007'; \
             printf '\\033]133;A\\007p3 \\033]133;B\\007'",
        );
        wait_for(&rx, |event| matches!(event, TerminalEvent::ChildExit(_)));
        let snapshot = terminal.snapshot();
        let marks: Vec<_> = snapshot
            .prompts
            .iter()
            .map(|(row, status)| (row_text(&snapshot, *row), *status))
            .collect();
        assert_eq!(
            marks,
            [
                ("> cmd".to_string(), CommandStatus::Succeeded),
                ("p3".to_string(), CommandStatus::Pending),
            ]
        );
    }

    #[test]
    fn searches_the_scrollback_from_the_bottom_up() {
        let (terminal, rx) = spawn_sh(TWO_COMMANDS);
        wait_for(&rx, |event| matches!(event, TerminalEvent::ChildExit(_)));

        let current_row = |terminal: &Terminal| {
            let snapshot = terminal.snapshot();
            (0..snapshot.lines)
                .find(|row| {
                    snapshot.rows[*row]
                        .iter()
                        .any(|run| run.search == SearchHighlight::Current)
                })
                .map(|row| row_text(&snapshot, row))
        };

        // "line2" está en line2 y line20…29: la más reciente primero.
        assert!(terminal.set_search("line2"));
        assert!(terminal.is_searching());
        assert_eq!(current_row(&terminal).as_deref(), Some("line29"));
        assert!(terminal.search_step(SearchDirection::Older));
        assert_eq!(current_row(&terminal).as_deref(), Some("line28"));
        assert!(terminal.search_step(SearchDirection::Newer));
        assert_eq!(current_row(&terminal).as_deref(), Some("line29"));
        // Las demás a la vista se marcan sin ser la actual.
        let snapshot = terminal.snapshot();
        assert!(
            snapshot
                .rows
                .iter()
                .flatten()
                .any(|run| run.search == SearchHighlight::Match)
        );

        // Literal (un `.` no es comodín) y con mayúsculas, exacta.
        assert!(!terminal.set_search("line.1"));
        assert!(!terminal.set_search("LINE2"));
        assert!(terminal.set_search("line1"));
        assert!(!terminal.set_search(""), "vacía apaga la búsqueda");
        assert!(!terminal.is_searching());
        assert!(
            terminal
                .snapshot()
                .rows
                .iter()
                .flatten()
                .all(|run| run.search == SearchHighlight::None)
        );
    }

    /// Un shell de verdad con la integración, en un `HOME` propio con esos
    /// archivos. `None` si no está instalado.
    fn spawn_integrated(
        shell: &str,
        files: &[(&str, &str)],
    ) -> Option<(Terminal, tempfile::TempDir)> {
        let program = ["/usr/bin", "/bin", "/usr/local/bin"]
            .iter()
            .map(|dir| format!("{dir}/{shell}"))
            .find(|path| std::path::Path::new(path).exists());
        let Some(program) = program else {
            eprintln!("{shell} no está instalado: prueba omitida");
            return None;
        };
        let home = tempfile::tempdir().unwrap();
        for (name, content) in files {
            std::fs::write(home.path().join(name), content).unwrap();
        }
        let mut options = TerminalOptions::new(home.path());
        options.program = Some(program);
        options.args = vec!["-l".into()];
        options
            .env
            .insert("HOME".into(), home.path().to_string_lossy().into_owned());
        options.env_remove = ["ENV", "ZDOTDIR", "HISTFILE", "VTE_VERSION"]
            .map(String::from)
            .to_vec();
        options.shell_integration = Some(home.path().join("con espacios"));
        options.size = TerminalSize {
            columns: 100,
            lines: 30,
            cell_width: 8,
            cell_height: 16,
        };
        Some((Terminal::spawn(options, |_| {}).expect("spawn"), home))
    }

    fn wait_for_text(terminal: &Terminal, text: &str) {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let snapshot = terminal.snapshot();
            let rows: Vec<_> = (0..snapshot.lines)
                .map(|row| row_text(&snapshot, row))
                .collect();
            if rows.iter().any(|row| row == text) {
                return;
            }
            assert!(Instant::now() < deadline, "falta {text:?}: {rows:#?}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Las líneas con marca y cómo terminaron, cuando `ready` se cumple.
    fn marked_lines(
        terminal: &Terminal,
        ready: impl Fn(&[(String, CommandStatus)]) -> bool,
    ) -> Vec<(String, CommandStatus)> {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let snapshot = terminal.snapshot();
            let lines: Vec<_> = snapshot
                .prompts
                .iter()
                .map(|(row, status)| (row_text(&snapshot, *row), *status))
                .collect();
            if ready(&lines) {
                return lines;
            }
            if Instant::now() > deadline {
                let screen: Vec<_> = (0..snapshot.lines)
                    .map(|row| row_text(&snapshot, row))
                    .collect();
                panic!("marcas: {lines:?}\npantalla: {screen:#?}");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Lo que se teclea en ambos shells y las marcas que deben quedar: una por
    /// comando, ninguna por el Enter en vacío, y la del prompt que espera.
    fn check_integrated_shell(terminal: &Terminal) {
        let idle = |lines: &[(String, CommandStatus)]| {
            lines.last().is_some_and(|(text, _)| text == "listo>")
        };
        marked_lines(terminal, idle);
        for (step, line) in ["true", "", "(exit 3)", "echo $SEEN"].iter().enumerate() {
            terminal.write(format!("{line}\r").into_bytes());
            let commands = [1, 1, 2, 3][step];
            // El Enter en vacío no cambia el conteo: se espera su prompt.
            if line.is_empty() {
                std::thread::sleep(Duration::from_millis(300));
            }
            marked_lines(terminal, |lines| idle(lines) && lines.len() == commands + 1);
        }
        assert_eq!(
            marked_lines(terminal, idle),
            [
                ("listo> true".to_string(), CommandStatus::Succeeded),
                ("listo> (exit 3)".to_string(), CommandStatus::Failed),
                ("listo> echo $SEEN".to_string(), CommandStatus::Succeeded),
                ("listo>".to_string(), CommandStatus::Pending),
            ]
        );
        // El `PROMPT_COMMAND` o `precmd` del usuario sigue viendo `$?`.
        wait_for_text(terminal, "estado=3");
    }

    // El bash 3.2 de macOS no se integra.
    #[cfg(target_os = "linux")]
    #[test]
    fn bash_marks_each_command_with_the_users_own_startup_files() {
        let profile = ". ~/.bashrc\n";
        // Un PROMPT_COMMAND que rehace el prompt y lee `$?`, como los temas.
        let bashrc = "PROMPT_COMMAND='last=$?; PS1=\"listo> \"; SEEN=\"estado=$last\"'\n";
        let Some((terminal, _home)) =
            spawn_integrated("bash", &[(".bash_profile", profile), (".bashrc", bashrc)])
        else {
            return;
        };
        check_integrated_shell(&terminal);

        // El shell queda como uno normal: ni modo POSIX ni variables nuestras.
        terminal.write(
            &b"clear; shopt -qo posix || echo normal:${ENV-}:${HISTFILE##*/}:$(shopt -q login_shell && echo login)\r"[..],
        );
        wait_for_text(&terminal, "normal::.bash_history:login");
    }

    #[test]
    fn zsh_marks_each_command_with_the_users_own_startup_files() {
        let zshrc =
            "unsetopt zle_bracketed_paste\nprecmd() { SEEN=\"estado=$?\"; PS1='listo> ' }\n";
        // El zshrc global de Ubuntu corre `compinit`, que se detiene a preguntar
        // si las carpetas de zsh tienen permisos abiertos (los runners de CI).
        let zshenv = "FROM_ENV=1\nskip_global_compinit=1\n";
        let Some((terminal, _home)) =
            spawn_integrated("zsh", &[(".zshenv", zshenv), (".zshrc", zshrc)])
        else {
            return;
        };
        check_integrated_shell(&terminal);
        terminal.write(&b"clear; echo normal:${ZDOTDIR-}:$FROM_ENV:${+MERGEON_USER_ZDOTDIR}\r"[..]);
        wait_for_text(&terminal, "normal::1:0");
    }
}
