//! `TerminalElement`: pinta la rejilla del terminal.
//!
//! En `prepaint` mide la celda con la fuente mono del tema, ajusta el tamaño
//! de la PTY al espacio disponible, copia la pantalla visible y da forma a cada
//! tramo con ancho forzado por celda (así la rejilla queda alineada aunque la
//! fuente de respaldo de un glifo no sea monoespaciada). En `paint` pinta
//! fondos, texto, cursor y el texto en composición del IME, registra la vista
//! como receptora de texto y sigue el arrastre del ratón en toda la ventana.

use gpui_kit::{
    App, Bounds, ContentMask, DispatchPhase, Element, ElementId, ElementInputHandler, Entity, Font,
    FontStyle, FontWeight, GlobalElementId, Hsla, InspectorElementId, IntoElement, LayoutId,
    MouseMoveEvent, MouseUpEvent, Pixels, Point, ShapedLine, SharedString, StrikethroughStyle,
    Style, TextAlign, TextRun, UnderlineStyle, Window, fill, font, outline, point, px, relative,
    size,
};
use mergeon_terminal::{
    CommandStatus, CursorShape, Flags, Run, SearchHighlight, Snapshot, TerminalSize,
};

use crate::TerminalView;
use crate::palette::TerminalPalette;

/// Alto de línea relativo al tamaño de letra.
const LINE_HEIGHT: f32 = 1.35;

pub struct TerminalElement {
    view: Entity<TerminalView>,
    focused: bool,
}

impl TerminalElement {
    pub fn new(view: Entity<TerminalView>, focused: bool) -> Self {
        Self { view, focused }
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct CellMetrics {
    pub font_size: Pixels,
    pub cell_width: Pixels,
    pub line_height: Pixels,
}

impl CellMetrics {
    pub(crate) fn measure(font: &Font, font_size: Pixels, window: &Window) -> Self {
        let text_system = window.text_system();
        let font_id = text_system.resolve_font(font);
        let cell_width = text_system
            .ch_advance(font_id, font_size)
            .unwrap_or(font_size * 0.6);
        Self {
            font_size,
            cell_width,
            line_height: (font_size * LINE_HEIGHT).round(),
        }
    }
}

struct PaintedText {
    origin: Point<Pixels>,
    line: ShapedLine,
}

pub struct TerminalPrepaint {
    backgrounds: Vec<(Bounds<Pixels>, Hsla)>,
    /// Marcas de comando en el margen (se pintan sin la máscara de la rejilla).
    gutter: Vec<(Bounds<Pixels>, Hsla)>,
    texts: Vec<PaintedText>,
    cursor: Option<(Bounds<Pixels>, CursorShape, Option<PaintedText>)>,
    /// Texto en composición del IME: fondo y texto subrayado.
    marked: Option<(Bounds<Pixels>, PaintedText)>,
    line_height: Pixels,
    palette: TerminalPalette,
}

impl IntoElement for TerminalElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for TerminalElement {
    type RequestLayoutState = ();
    type PrepaintState = TerminalPrepaint;

    fn id(&self) -> Option<ElementId> {
        Some("terminal-grid".into())
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = relative(1.).into();
        (window.request_layout(style, None, cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let palette = TerminalPalette::from_theme(cx);
        let (base_font, font_size) = self.view.read(cx).font(cx);
        let metrics = CellMetrics::measure(&base_font, font_size, window);

        let columns = (bounds.size.width / metrics.cell_width).floor().max(2.) as u16;
        let lines = (bounds.size.height / metrics.line_height).floor().max(1.) as u16;
        let grid_size = TerminalSize {
            columns,
            lines,
            cell_width: f32::from(metrics.cell_width).round() as u16,
            cell_height: f32::from(metrics.line_height).round() as u16,
        };
        let (snapshot, marked_text) = self.view.update(cx, |view, _| {
            view.set_layout(metrics, bounds.origin);
            (
                view.resize_and_snapshot(grid_size, &palette),
                view.marked_text().map(str::to_string),
            )
        });

        let mut prepaint = TerminalPrepaint {
            backgrounds: Vec::new(),
            gutter: Vec::new(),
            texts: Vec::new(),
            cursor: None,
            marked: None,
            line_height: metrics.line_height,
            palette,
        };
        let Some(snapshot) = snapshot else {
            return prepaint;
        };
        layout_snapshot(
            &snapshot,
            &base_font,
            metrics,
            bounds.origin,
            self.focused,
            &mut prepaint,
            window,
        );
        let cursor_bounds = snapshot.cursor.map(|cursor| {
            Bounds::new(
                point(
                    bounds.origin.x + metrics.cell_width * cursor.column as f32,
                    bounds.origin.y + metrics.line_height * cursor.line as f32,
                ),
                size(metrics.cell_width, metrics.line_height),
            )
        });
        if let (Some(text), Some(cursor)) = (marked_text, cursor_bounds) {
            prepaint.marked = Some(layout_marked(
                &text, &base_font, metrics, cursor, palette, window,
            ));
        }
        self.view
            .update(cx, |view, _| view.set_cursor_bounds(cursor_bounds));
        prepaint
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus = self.view.read(cx).focus_handle_ref().clone();
        window.handle_input(
            &focus,
            ElementInputHandler::new(bounds, self.view.clone()),
            cx,
        );

        // El arrastre (selección o informe al programa) sigue fuera del terminal.
        let view = self.view.clone();
        window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
            if phase == DispatchPhase::Bubble {
                view.update(cx, |view, cx| view.on_mouse_drag(event, cx));
            }
        });
        let view = self.view.clone();
        window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx| {
            if phase == DispatchPhase::Bubble {
                view.update(cx, |view, cx| view.on_mouse_release(event, cx));
            }
        });

        for (rect, color) in &prepaint.gutter {
            window.paint_quad(fill(*rect, *color).corner_radii(px(1.5)));
        }
        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            for (rect, color) in &prepaint.backgrounds {
                window.paint_quad(fill(*rect, *color));
            }
            for text in &prepaint.texts {
                let _ = text.line.paint(
                    text.origin,
                    prepaint.line_height,
                    TextAlign::Left,
                    None,
                    window,
                    cx,
                );
            }
            if let Some((rect, shape, glyph)) = &prepaint.cursor {
                let color = prepaint.palette.cursor;
                match shape {
                    CursorShape::Block => {
                        window.paint_quad(fill(*rect, color));
                        if let Some(glyph) = glyph {
                            let _ = glyph.line.paint(
                                glyph.origin,
                                prepaint.line_height,
                                TextAlign::Left,
                                None,
                                window,
                                cx,
                            );
                        }
                    }
                    CursorShape::Beam => {
                        window.paint_quad(fill(
                            Bounds::new(rect.origin, size(px(2.), rect.size.height)),
                            color,
                        ));
                    }
                    CursorShape::Underline => {
                        window.paint_quad(fill(
                            Bounds::new(
                                point(rect.origin.x, rect.bottom() - px(2.)),
                                size(rect.size.width, px(2.)),
                            ),
                            color,
                        ));
                    }
                    CursorShape::HollowBlock | CursorShape::Hidden => {
                        window.paint_quad(outline(*rect, color, gpui_kit::BorderStyle::Solid));
                    }
                }
            }
            if let Some((rect, text)) = &prepaint.marked {
                window.paint_quad(fill(*rect, prepaint.palette.background));
                let _ = text.line.paint(
                    text.origin,
                    prepaint.line_height,
                    TextAlign::Left,
                    None,
                    window,
                    cx,
                );
            }
        });
    }
}

fn run_font(base: &Font, flags: Flags) -> Font {
    let mut font = base.clone();
    if flags.contains(Flags::BOLD) {
        font.weight = FontWeight::BOLD;
    }
    if flags.contains(Flags::ITALIC) {
        font.style = FontStyle::Italic;
    }
    font
}

fn text_run(run: &Run, font: Font, color: Hsla) -> TextRun {
    let underline = run
        .flags
        .intersects(Flags::ALL_UNDERLINES)
        .then_some(UnderlineStyle {
            thickness: px(1.),
            color: Some(color),
            wavy: run.flags.contains(Flags::UNDERCURL),
        });
    let strikethrough = run
        .flags
        .contains(Flags::STRIKEOUT)
        .then_some(StrikethroughStyle {
            thickness: px(1.),
            color: Some(color),
        });
    TextRun {
        len: run.text.len(),
        font,
        color,
        background_color: None,
        underline,
        strikethrough,
    }
}

fn layout_snapshot(
    snapshot: &Snapshot,
    base_font: &Font,
    metrics: CellMetrics,
    origin: Point<Pixels>,
    focused: bool,
    out: &mut TerminalPrepaint,
    window: &mut Window,
) {
    let palette = out.palette;
    let text_system = window.text_system().clone();
    let cell_origin = |line: usize, column: usize| {
        point(
            origin.x + metrics.cell_width * column as f32,
            origin.y + metrics.line_height * line as f32,
        )
    };

    for (line, runs) in snapshot.rows.iter().enumerate() {
        for run in runs {
            let rect = Bounds::new(
                cell_origin(line, run.column),
                size(metrics.cell_width * run.cells as f32, metrics.line_height),
            );
            let background = if run.selected {
                Some(palette.selection)
            } else {
                match run.search {
                    SearchHighlight::Current => Some(palette.search_current),
                    SearchHighlight::Match => Some(palette.search_match),
                    SearchHighlight::None => palette.resolve(run.bg, true),
                }
            };
            if let Some(color) = background {
                out.backgrounds.push((rect, color));
            }

            let decorated = run
                .flags
                .intersects(Flags::ALL_UNDERLINES | Flags::STRIKEOUT);
            if run.text.trim().is_empty() && !decorated {
                continue;
            }
            let mut color = palette.resolve(run.fg, false).unwrap_or(palette.foreground);
            if run.flags.contains(Flags::DIM) {
                color = color.opacity(0.66);
            }
            let text: SharedString = run.text.clone().into();
            let shaped = text_system.shape_line(
                text,
                metrics.font_size,
                &[text_run(run, run_font(base_font, run.flags), color)],
                Some(metrics.cell_width * if run.wide { 2. } else { 1. }),
            );
            out.texts.push(PaintedText {
                origin: rect.origin,
                line: shaped,
            });
        }
    }

    // Marcas de comando (OSC 133) en el margen izquierdo, fuera de la rejilla.
    for (line, status) in &snapshot.prompts {
        let color = match status {
            CommandStatus::Pending => palette.prompt_pending,
            CommandStatus::Succeeded => palette.prompt_succeeded,
            CommandStatus::Failed => palette.prompt_failed,
        };
        let origin = cell_origin(*line, 0);
        out.gutter.push((
            Bounds::new(
                point(origin.x - px(6.), origin.y + px(2.)),
                size(px(3.), metrics.line_height - px(4.)),
            ),
            color,
        ));
    }

    if let Some(cursor) = snapshot.cursor {
        let rect = Bounds::new(
            cell_origin(cursor.line, cursor.column),
            size(metrics.cell_width, metrics.line_height),
        );
        let shape = if focused {
            cursor.shape
        } else {
            CursorShape::HollowBlock
        };
        // En el bloque, el carácter bajo el cursor se repinta con el color de fondo.
        let glyph = (shape == CursorShape::Block)
            .then(|| glyph_at(snapshot, cursor.line, cursor.column))
            .flatten()
            .map(|(ch, flags)| {
                let text: SharedString = ch.to_string().into();
                let run = TextRun {
                    len: text.len(),
                    font: run_font(base_font, flags),
                    color: palette.background,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                };
                PaintedText {
                    origin: rect.origin,
                    line: text_system.shape_line(
                        text,
                        metrics.font_size,
                        &[run],
                        Some(metrics.cell_width),
                    ),
                }
            });
        out.cursor = Some((rect, shape, glyph));
    }
}

/// El texto en composición, desde el cursor, subrayado y con el ancho que
/// ocupará en la rejilla.
fn layout_marked(
    text: &str,
    base_font: &Font,
    metrics: CellMetrics,
    cursor: Bounds<Pixels>,
    palette: TerminalPalette,
    window: &mut Window,
) -> (Bounds<Pixels>, PaintedText) {
    let text: SharedString = text.to_string().into();
    let run = TextRun {
        len: text.len(),
        font: base_font.clone(),
        color: palette.foreground,
        background_color: None,
        underline: Some(UnderlineStyle {
            thickness: px(1.),
            color: Some(palette.foreground),
            wavy: false,
        }),
        strikethrough: None,
    };
    let line = window
        .text_system()
        .shape_line(text, metrics.font_size, &[run], None);
    let width = line.width.max(metrics.cell_width);
    (
        Bounds::new(cursor.origin, size(width, metrics.line_height)),
        PaintedText {
            origin: cursor.origin,
            line,
        },
    )
}

fn glyph_at(snapshot: &Snapshot, line: usize, column: usize) -> Option<(char, Flags)> {
    let run = snapshot
        .rows
        .get(line)?
        .iter()
        .find(|run| run.column <= column && column < run.column + run.cells)?;
    let ch = run.text.chars().nth(column - run.column)?;
    (!ch.is_whitespace()).then_some((ch, run.flags))
}

/// Fuente del terminal: la mono del tema.
pub(crate) fn terminal_font(family: SharedString) -> Font {
    font(family)
}
