//! Everything around the transcript: status bar, footer, composer, slash menu, queue,
//! spinner, cards, pickers, help and the welcome box. Each returns rows; `render::mod`
//! places them.

use ratatui::style::{Modifier, Style};

use crate::app::App;
use crate::app::completion::CommandEntry;
use crate::app::dialogs::{ApprovalCard, ClarifyCard, Dialog, asks_every_time, choice_key, choice_label};
use crate::app::pickers::{Picker, PickerKind};
use crate::app::status::{Tone, format_elapsed, status_lines};
use crate::app::transcript::Level;
use crate::glyphs;
use crate::text::{Seg, WLine, WrapMode, pad, sanitize, truncate, width, wrap};
use crate::theme::Theme;

/// Most rows the draft shows before it scrolls inside the box.
const COMPOSER_MAX_ROWS: usize = 8;
/// Most rows of the slash menu.
const POPUP_ROWS: usize = 8;
/// Most rows of a command shown on an approval card.
const CARD_COMMAND_ROWS: usize = 8;

pub fn spinner_frame(app: &App) -> usize {
    let since = match &app.turn {
        Some(t) => app.now.duration_since(t.started),
        None => std::time::Duration::ZERO,
    };
    (since.as_millis() / 90) as usize
}

fn tone_style(t: Tone, bold: bool, theme: &Theme) -> Style {
    let s = match t {
        Tone::Model => theme.accent,
        Tone::Good => theme.success,
        Tone::Warn => theme.warning,
        Tone::Bad => theme.error,
        Tone::Busy => theme.accent,
        Tone::Muted => theme.muted,
        Tone::Agents => theme.accent_dim,
        Tone::Plain => theme.text,
    };
    if bold { s.add_modifier(Modifier::BOLD) } else { s }
}

pub fn status_rows(app: &App, w: usize, theme: &Theme) -> Vec<WLine> {
    let state = app.status_state();
    status_lines(&state, w)
        .into_iter()
        .map(|row| {
            let segs: Vec<Seg> =
                row.into_iter().map(|p| Seg::new(p.text, tone_style(p.tone, p.bold, theme))).collect();
            WLine::from_segs(&segs)
        })
        .collect()
}

pub fn footer_row(app: &App, w: usize, theme: &Theme) -> WLine {
    let line = |text: String, style: Style| {
        WLine::from_segs(&[Seg::plain("  "), Seg::new(truncate(&text, w.saturating_sub(2)), style)])
    };
    if app.exit_is_armed() {
        return line("Press Ctrl+C again to exit".into(), theme.warning);
    }
    if let Some((text, level)) = app.flash_text() {
        let style = match level {
            Level::Error => theme.error,
            Level::Warn => theme.warning,
            Level::Success => theme.success,
            Level::Info => theme.muted,
        };
        return line(text.to_string(), style);
    }
    let unseen = app.unseen_lines();
    if unseen > 0 {
        return line(
            format!("↓ {unseen} more line{} below · PgDn or Esc to jump", if unseen == 1 { "" } else { "s" }),
            theme.accent,
        );
    }
    if !app.dialogs.is_empty() || app.picker.is_some() {
        return WLine::blank();
    }
    let mut hint = String::new();
    if app.info.pending_images > 0 {
        let n = app.info.pending_images;
        hint.push_str(&format!("{n} file{} attached · ", if n == 1 { "" } else { "s" }));
    }
    if app.busy() {
        hint.push_str(if app.composer.is_empty() {
            "esc to interrupt"
        } else {
            "enter to queue · esc to interrupt"
        });
    } else if app.composer.text().contains('\n') {
        hint.push_str("enter to send · ctrl+c to clear");
    } else {
        hint.push_str("? for shortcuts");
    }
    if !app.mouse {
        hint.push_str(" · mouse off");
    }
    line(hint, theme.faint)
}

pub fn spinner_row(app: &App, w: usize, theme: &Theme) -> Option<WLine> {
    let frame = glyphs::SPINNER[spinner_frame(app) % glyphs::SPINNER.len()];
    let Some(turn) = &app.turn else {
        if app.slash_pending > 0 {
            return Some(WLine::from_segs(&[
                Seg::new(format!("{frame} "), theme.accent),
                Seg::new("Working…", theme.accent),
            ]));
        }
        return None;
    };
    let label = if turn.interrupting {
        "Interrupting".to_string()
    } else if turn.activity == "thinking" || turn.activity.is_empty() {
        glyphs::SPINNER_VERBS[(turn.turn_id as usize) % glyphs::SPINNER_VERBS.len()].to_string()
    } else {
        let mut a = turn.activity.clone();
        if let Some(first) = a.get(0..1) {
            let up = first.to_uppercase();
            a.replace_range(0..1, &up);
        }
        a
    };
    let elapsed = format_elapsed(app.now.duration_since(turn.started));
    let mut detail = elapsed;
    if !turn.interrupting {
        detail.push_str(" · esc to interrupt");
    }
    let (running, _) = app.transcript.subagent_counts();
    let mut segs = vec![
        Seg::new(format!("{frame} "), theme.accent),
        Seg::new(format!("{label}…"), theme.accent.add_modifier(Modifier::BOLD)),
        Seg::new(format!(" ({detail})"), theme.muted),
    ];
    if running > 0 {
        segs.push(Seg::new(
            format!("  {} {running} agent{} working", glyphs::AGENTS, if running == 1 { "" } else { "s" }),
            theme.accent_dim,
        ));
    }
    Some(clip(segs, w))
}

/// One row cut to `w` columns.
fn clip(segs: Vec<Seg>, w: usize) -> WLine {
    let mut out = Vec::new();
    let mut left = w;
    for s in segs {
        let sw = width(&s.text);
        if sw <= left {
            left -= sw;
            out.push(s);
        } else {
            if left > 0 {
                out.push(Seg { text: truncate(&s.text, left), ..s });
            }
            break;
        }
    }
    WLine::from_segs(&out)
}

/// The slash menu and the queue, stacked above the composer.
pub fn above_composer(app: &App, w: usize, theme: &Theme) -> Vec<WLine> {
    let mut rows = Vec::new();
    let cands = app.popup();
    if !cands.is_empty() {
        rows.extend(popup_rows(&app.catalog, &cands, app.popup_selected, w, theme));
    }
    if let Some(next) = app.waiting().next()
        && app.dialogs.is_empty()
        && app.picker.is_none()
    {
        let n = app.waiting().count();
        let next = sanitize(next).replace('\n', " ");
        rows.push(clip(
            vec![
                Seg::new(
                    format!("{} {n} queued", glyphs::QUEUED),
                    theme.accent_dim.add_modifier(Modifier::BOLD),
                ),
                Seg::new(" · next: ", theme.muted),
                Seg::new(next, theme.text),
            ],
            w,
        ));
        rows.push(clip(vec![Seg::new("  ctrl+x drop next · ctrl+q clear all", theme.faint)], w));
    }
    rows
}

fn popup_rows(
    catalog: &[CommandEntry],
    cands: &[usize],
    selected: usize,
    w: usize,
    theme: &Theme,
) -> Vec<WLine> {
    let selected = selected.min(cands.len() - 1);
    let start = if selected >= POPUP_ROWS { selected + 1 - POPUP_ROWS } else { 0 };
    let shown = &cands[start..cands.len().min(start + POPUP_ROWS)];
    let name_w = shown
        .iter()
        .map(|i| {
            width(&catalog[*i].name)
                + 1
                + if catalog[*i].args_hint.is_empty() { 0 } else { width(&catalog[*i].args_hint) + 1 }
        })
        .max()
        .unwrap_or(8)
        .min(28);
    let mut rows = Vec::new();
    for (k, idx) in shown.iter().enumerate() {
        let c = &catalog[*idx];
        let is_sel = start + k == selected;
        let mut name = format!("/{}", c.name);
        if !c.args_hint.is_empty() {
            name.push(' ');
            name.push_str(&c.args_hint);
        }
        let name = pad(&truncate(&name, name_w), name_w);
        let pointer = if is_sel { format!("{} ", glyphs::POINTER) } else { "  ".to_string() };
        let (ps, ns) = if is_sel { (theme.accent, theme.selected) } else { (theme.faint, theme.text) };
        let mut help = c.help.clone();
        if !c.aliases.is_empty() {
            help.push_str(&format!(
                " ({})",
                c.aliases.iter().map(|a| format!("/{a}")).collect::<Vec<_>>().join(", ")
            ));
        }
        let segs = vec![
            Seg::new(pointer, ps),
            Seg::new(name, ns),
            Seg::new("  ", theme.muted),
            Seg::new(help, theme.muted),
        ];
        rows.push(clip(segs, w));
    }
    let more = cands.len().saturating_sub(start + shown.len()) + start;
    if more > 0 {
        rows.push(clip(
            vec![Seg::new(
                format!("  {} {more} more · ↑↓ to move · tab to complete", glyphs::MORE),
                theme.faint,
            )],
            w,
        ));
    }
    rows
}

/// The bottom panel: the composer, or what replaces it.
pub struct Bottom {
    pub rows: Vec<WLine>,
    /// The caret, relative to the panel's first row.
    pub cursor: Option<(usize, usize)>,
    /// The clarify box's clickable rows: (panel row, box row).
    pub hits: Vec<(usize, usize)>,
}

pub fn bottom_panel(app: &App, w: usize, height: usize, theme: &Theme) -> Bottom {
    if let Some(dialog) = app.dialogs.front() {
        let pending = app.dialogs.len();
        return match dialog {
            Dialog::Approval(card) => {
                Bottom { rows: approval_rows(card, pending, w, theme), cursor: None, hits: Vec::new() }
            }
            Dialog::Clarify(card) => clarify_panel(card, w, theme),
        };
    }
    if let Some(picker) = &app.picker {
        return picker_panel(picker, w, height, theme);
    }
    composer_panel(app, w, height, theme)
}

fn composer_panel(app: &App, w: usize, height: usize, theme: &Theme) -> Bottom {
    let rule_style = if app.busy() { theme.faint } else { theme.accent_dim };
    let rule = WLine::from_segs(&[Seg::new("─".repeat(w), rule_style)]);
    let prompt = format!("{} ", glyphs::PROMPT);
    // The prompt and its space at every width; the draft gets the rest.
    let room = w.saturating_sub(2).max(1);
    let max_rows = COMPOSER_MAX_ROWS.min((height / 3).max(1));
    let mut rows = vec![rule.clone()];
    let cursor;
    if app.composer.is_empty() {
        let placeholder = if app.busy() {
            "Type to queue a message for after this turn"
        } else {
            "Ask anything · / for commands"
        };
        rows.push(WLine::from_segs(&[
            Seg::new(prompt, theme.accent),
            Seg::new(truncate(placeholder, room), theme.faint),
        ]));
        cursor = Some((1, 2));
    } else {
        let (lines, (crow, ccol)) = app.composer.layout(room);
        let start = if crow >= max_rows { crow + 1 - max_rows } else { 0 };
        let end = lines.len().min(start + max_rows);
        for (i, line) in lines[start..end].iter().enumerate() {
            let lead = if start + i == 0 { Seg::new(prompt.clone(), theme.accent) } else { Seg::plain("  ") };
            rows.push(WLine::from_segs(&[lead, Seg::new(line.clone(), theme.text)]));
        }
        cursor = Some((1 + crow - start, 2 + ccol));
        if end < lines.len() || start > 0 {
            let note = format!("{} {}/{} lines", glyphs::MORE, crow + 1, lines.len());
            rows.push(WLine::from_segs(&[Seg::plain("  "), Seg::new(note, theme.faint)]));
        }
    }
    rows.push(rule);
    Bottom { rows, cursor, hits: Vec::new() }
}

/// Lines inside a rounded box `w` columns wide; `inner` rows must fit `w - 4`.
pub fn boxed(inner: Vec<WLine>, w: usize, title: Vec<Seg>, border: Style) -> Vec<WLine> {
    let w = w.max(6);
    let inner_w = w - 4;
    let mut top = vec![Seg::new("╭─", border)];
    let mut used = 2;
    if !title.is_empty() {
        top.push(Seg::new(" ", border));
        used += 1;
        for s in title {
            let room = (w - 2).saturating_sub(used + 1);
            let text = truncate(&s.text, room);
            used += width(&text);
            top.push(Seg { text, ..s });
        }
        top.push(Seg::new(" ", border));
        used += 1;
    }
    top.push(Seg::new(format!("{}╮", "─".repeat((w - 1).saturating_sub(used))), border));
    let mut out = vec![WLine::from_segs(&top)];
    for mut row in inner {
        let rw = row.width();
        let fill = inner_w.saturating_sub(rw);
        row.line.spans.insert(0, ratatui::text::Span::styled("│ ", border));
        for l in &mut row.links {
            l.col += 2;
        }
        row.line.spans.push(ratatui::text::Span::raw(" ".repeat(fill)));
        row.line.spans.push(ratatui::text::Span::styled(" │", border));
        out.push(row);
    }
    out.push(WLine::from_segs(&[Seg::new(format!("╰{}╯", "─".repeat(w - 2)), border)]));
    out
}

fn approval_rows(card: &ApprovalCard, pending: usize, w: usize, theme: &Theme) -> Vec<WLine> {
    let inner = w.saturating_sub(4).max(2);
    let mut rows = Vec::new();
    let cmd_first = [Seg::new("$ ", theme.accent)];
    let cmd_cont = [Seg::plain("  ")];
    let mut cmd_rows = Vec::new();
    for (i, line) in sanitize(&card.request.command).split('\n').enumerate() {
        let f: &[Seg] = if i == 0 { &cmd_first } else { &cmd_cont };
        cmd_rows.extend(wrap(&[Seg::new(line, theme.strong)], inner, f, &cmd_cont, WrapMode::Char));
    }
    if cmd_rows.len() > CARD_COMMAND_ROWS {
        let hidden = cmd_rows.len() - CARD_COMMAND_ROWS + 1;
        cmd_rows.truncate(CARD_COMMAND_ROWS - 1);
        cmd_rows.push(WLine::from_segs(&[Seg::new(
            format!("  {} {hidden} more lines", glyphs::MORE),
            theme.faint,
        )]));
    }
    rows.extend(cmd_rows);
    let mut why = card.request.description.trim().to_string();
    if !card.request.tool_name.is_empty() {
        why = if why.is_empty() {
            card.request.tool_name.clone()
        } else {
            format!("{why} · {}", card.request.tool_name)
        };
    }
    if !why.is_empty() {
        rows.extend(wrap(&[Seg::new(sanitize(&why), theme.muted)], inner, &[], &[], WrapMode::Word));
    }
    rows.push(WLine::blank());
    // The answers: in a row when they fit, else one per line.
    let labels: Vec<(String, bool)> = card
        .offered
        .iter()
        .enumerate()
        .map(|(i, c)| (format!("{} {}", choice_key(*c), choice_label(*c)), i == card.selected))
        .collect();
    let one_row: usize = labels.iter().map(|(l, _)| width(l) + 4).sum();
    if one_row <= inner {
        let mut segs = Vec::new();
        for (label, sel) in &labels {
            if *sel {
                segs.push(Seg::new(format!("{} ", glyphs::POINTER), theme.accent));
                segs.push(Seg::new(label.clone(), theme.selected));
            } else {
                segs.push(Seg::plain("  "));
                segs.push(Seg::new(label.clone(), theme.text));
            }
            segs.push(Seg::plain("  "));
        }
        rows.push(clip(segs, inner));
    } else {
        for (label, sel) in &labels {
            let (p, s) = if *sel {
                (format!("{} ", glyphs::POINTER), theme.selected)
            } else {
                ("  ".into(), theme.text)
            };
            rows.push(clip(vec![Seg::new(p, theme.accent), Seg::new(label.clone(), s)], inner));
        }
    }
    if asks_every_time(&card.offered) {
        rows.extend(wrap(
            &[Seg::new("Asked every time: a yes here is not remembered.", theme.muted)],
            inner,
            &[],
            &[],
            WrapMode::Word,
        ));
    }
    rows.push(clip(
        vec![Seg::new("←→ choose · enter confirm · esc deny · shift+tab mode", theme.faint)],
        inner,
    ));
    let mut title = vec![
        Seg::new(format!("{} ", glyphs::WARN), theme.warning),
        Seg::new("Allow this command?", theme.warning.add_modifier(Modifier::BOLD)),
    ];
    if pending > 1 {
        title.push(Seg::new(format!(" (1 of {pending})"), theme.muted));
    }
    boxed(rows, w, title, theme.warning)
}

fn clarify_panel(card: &ClarifyCard, w: usize, theme: &Theme) -> Bottom {
    let inner = w.saturating_sub(4).max(2);
    let mut rows = wrap(&[Seg::new(sanitize(&card.question), theme.strong)], inner, &[], &[], WrapMode::Word);
    rows.push(WLine::blank());
    let mut hits = Vec::new();
    let numbered = !card.choices.is_empty();
    // "❯ 1. " before each row; the lines under it line up with the label.
    let lead_w = if numbered { 5 } else { 2 };
    let indent = Seg::plain(" ".repeat(lead_w));
    let lead = |row: usize, sel: bool| -> Vec<Seg> {
        let pointer = if sel { format!("{} ", glyphs::POINTER) } else { "  ".into() };
        let mut segs = vec![Seg::new(pointer, theme.accent)];
        if numbered {
            segs.push(Seg::new(format!("{}. ", row + 1), if sel { theme.accent } else { theme.muted }));
        }
        segs
    };
    for (i, c) in card.choices.iter().enumerate() {
        let sel = i == card.selected;
        let first = rows.len();
        rows.extend(wrap(
            &[Seg::new(sanitize(&c.label), if sel { theme.selected } else { theme.text })],
            inner,
            &lead(i, sel),
            std::slice::from_ref(&indent),
            WrapMode::Word,
        ));
        if !c.description.is_empty() {
            rows.extend(wrap(
                &[Seg::new(sanitize(&c.description), theme.muted)],
                inner,
                std::slice::from_ref(&indent),
                std::slice::from_ref(&indent),
                WrapMode::Word,
            ));
        }
        hits.extend((first..rows.len()).map(|r| (r, i)));
    }
    // The last row: the user's own answer, typed in place.
    let other = card.other_row();
    let sel = card.on_other();
    let first = rows.len();
    let mut cursor = None;
    if sel || card.choices.is_empty() {
        let room = inner.saturating_sub(lead_w).max(1);
        let (lines, (crow, ccol)) = card.input.layout(room);
        for (i, line) in lines.iter().enumerate() {
            let mut segs = if i == 0 { lead(other, true) } else { vec![indent.clone()] };
            if card.input.is_empty() {
                segs.push(Seg::new("Type your answer", theme.faint));
            } else {
                segs.push(Seg::new(line.clone(), theme.text));
            }
            rows.push(WLine::from_segs(&segs));
        }
        let col = if card.input.is_empty() { 0 } else { ccol };
        // +1 for the top border, +2 for the left border and its space.
        cursor = Some((1 + first + crow, 2 + lead_w + col));
    } else {
        let mut segs = lead(other, false);
        if card.input.is_empty() {
            segs.push(Seg::new("Type your own answer", theme.muted));
        } else {
            segs.push(Seg::new(
                truncate(&card.input.text().replace('\n', " "), inner.saturating_sub(lead_w)),
                theme.text,
            ));
        }
        rows.push(clip(segs, inner));
    }
    hits.extend((first..rows.len()).map(|r| (r, other)));
    rows.push(WLine::blank());
    let hint = if !numbered {
        "enter send · esc skip".to_string()
    } else if sel {
        "↑↓ choose · enter send · esc skip".to_string()
    } else {
        format!("↑↓ choose · enter or 1-{} pick · type to answer · esc skip", other + 1)
    };
    rows.push(clip(vec![Seg::new(hint, theme.faint)], inner));
    let title =
        vec![Seg::new("? ", theme.accent), Seg::new("Question", theme.accent.add_modifier(Modifier::BOLD))];
    // The box's top border comes first.
    let hits = hits.into_iter().map(|(r, row)| (r + 1, row)).collect();
    Bottom { rows: boxed(rows, w, title, theme.accent_dim), cursor, hits }
}

fn picker_panel(picker: &Picker, w: usize, height: usize, theme: &Theme) -> Bottom {
    let inner = w.saturating_sub(4).max(2);
    let visible = picker.visible();
    let max_rows = (height / 2).saturating_sub(5).clamp(3, 12);
    let mut rows = Vec::new();
    let filter_row = rows.len();
    rows.push(WLine::from_segs(&[
        Seg::new("filter ", theme.muted),
        if picker.filter.is_empty() {
            Seg::new("type to narrow the list", theme.faint)
        } else {
            Seg::new(picker.filter.clone(), theme.text)
        },
    ]));
    if visible.is_empty() {
        rows.push(clip(vec![Seg::new("No matches", theme.muted)], inner));
    }
    let selected = picker.selected.min(visible.len().saturating_sub(1));
    let start = if selected >= max_rows { selected + 1 - max_rows } else { 0 };
    let label_w =
        visible.iter().map(|i| width(&picker.items[*i].label)).max().unwrap_or(0).min(inner / 2 + 4);
    for (k, idx) in visible.iter().enumerate().skip(start).take(max_rows) {
        let item = &picker.items[*idx];
        let sel = k == selected;
        let pointer = if sel { format!("{} ", glyphs::POINTER) } else { "  ".to_string() };
        let label = pad(&truncate(&sanitize(&item.label), label_w), label_w);
        let mut segs = vec![
            Seg::new(pointer, theme.accent),
            Seg::new(label, if sel { theme.selected } else { theme.text }),
        ];
        // A provider row opens its models.
        if picker.kind == PickerKind::Provider {
            segs.push(Seg::new(" ›", if sel { theme.accent } else { theme.faint }));
        }
        if item.current {
            segs.push(Seg::new(format!(" {}", glyphs::CHECK), theme.success));
        }
        if !item.detail.is_empty() {
            segs.push(Seg::new(format!("  {}", item.detail), theme.muted));
        }
        rows.push(clip(segs, inner));
    }
    if visible.len() > max_rows {
        rows.push(clip(
            vec![Seg::new(format!("{} {} of {}", glyphs::MORE, selected + 1, visible.len()), theme.faint)],
            inner,
        ));
    }
    rows.push(clip(vec![Seg::new(picker.hint(), theme.faint)], inner));
    let title = vec![Seg::new(picker.title.clone(), theme.accent.add_modifier(Modifier::BOLD))];
    let cursor = Some((1 + filter_row, 2 + 7 + width(&picker.filter)));
    Bottom { rows: boxed(rows, w, title, theme.accent_dim), cursor, hits: Vec::new() }
}

/// The help overlay: keys, then commands.
pub fn help_rows(app: &App, w: usize, theme: &Theme) -> Vec<WLine> {
    const KEYS: &[(&str, &str)] = &[
        ("enter", "send (queued while a turn runs)"),
        ("shift+enter · alt+enter · ctrl+j", "new line (or end a line with \\)"),
        ("ctrl+enter", "send, even from the command menu"),
        ("↑ ↓", "previous / next message"),
        ("tab", "complete a /command"),
        ("esc", "interrupt the turn · close the menu"),
        ("ctrl+c", "clear the draft · interrupt · twice to exit"),
        ("ctrl+d", "exit (on an empty draft)"),
        ("shift+tab", "next permission mode: normal, accept edits, plan, auto"),
        ("ctrl+t", "show / hide reasoning"),
        ("ctrl+g", "show / hide the subagent panes"),
        ("ctrl+y", "copy the last answer"),
        ("drag", "select text and copy it (shift+drag: the terminal's own selection)"),
        ("ctrl+x · ctrl+q", "drop the next queued message · clear the queue"),
        ("pgup pgdn · shift+↑↓ · wheel", "scroll the transcript"),
        ("ctrl+home · ctrl+end", "top / bottom of the transcript"),
        ("ctrl+l", "redraw the screen"),
        ("ctrl+a e w u k", "line editing, as in a shell"),
    ];
    let mut rows = vec![WLine::from_segs(&[
        Seg::new("Shortcuts", theme.heading),
        Seg::new("  any key to close", theme.faint),
    ])];
    let key_w = KEYS.iter().map(|(k, _)| width(k)).max().unwrap_or(10).min(w / 2);
    for (k, d) in KEYS {
        let first =
            [Seg::plain("  "), Seg::new(pad(&truncate(k, key_w), key_w), theme.accent), Seg::plain("  ")];
        let cont = [Seg::plain(" ".repeat(key_w + 4))];
        rows.extend(wrap(&[Seg::new(*d, theme.text)], w, &first, &cont, WrapMode::Word));
    }
    rows.push(WLine::blank());
    rows.push(WLine::from_segs(&[Seg::new("Commands", theme.heading)]));
    let name_w = app.catalog.iter().map(|c| width(&c.name) + 1).max().unwrap_or(8).min(w / 3);
    for c in &app.catalog {
        let mut help = c.help.clone();
        if !c.args_hint.is_empty() {
            help = format!("{}  {help}", c.args_hint);
        }
        let first = [
            Seg::plain("  "),
            Seg::new(pad(&format!("/{}", c.name), name_w), theme.accent),
            Seg::plain("  "),
        ];
        let cont = [Seg::plain(" ".repeat(name_w + 4))];
        rows.extend(wrap(&[Seg::new(help, theme.muted)], w, &first, &cont, WrapMode::Word));
    }
    rows
}

/// The welcome box at the top of the transcript.
pub fn welcome_rows(app: &App, w: usize, theme: &Theme) -> Vec<WLine> {
    let name = clite_core::DISPLAY_NAME;
    let version = format!("v{}", clite_core::VERSION);
    if w < 28 {
        return vec![WLine::from_segs(&[
            Seg::new(format!("{} ", glyphs::THOUGHT), theme.accent),
            Seg::new(truncate(name, w.saturating_sub(2)), theme.heading),
        ])];
    }
    let bw = w.min(72);
    let inner = bw - 4;
    let field = |label: &str, value: String, style: Style| -> WLine {
        clip(vec![Seg::new(format!("  {}", pad(label, 9)), theme.muted), Seg::new(value, style)], inner)
    };
    let mut rows = vec![
        clip(
            vec![
                Seg::new(format!("{} ", glyphs::THOUGHT), theme.accent),
                Seg::new(name, theme.heading),
                Seg::new(format!("  {version}"), theme.faint),
            ],
            inner,
        ),
        WLine::blank(),
    ];
    let model = if app.status.model.is_empty() { "…".to_string() } else { app.status.model.clone() };
    let model =
        if app.status.provider.is_empty() { model } else { format!("{model} · {}", app.status.provider) };
    rows.push(field("model", model, theme.text));
    let cwd = if !app.status.home.is_empty() && app.status.cwd.starts_with(&app.status.home) {
        format!("~{}", &app.status.cwd[app.status.home.len()..])
    } else {
        app.status.cwd.clone()
    };
    if !cwd.is_empty() {
        rows.push(field("cwd", crate::text::truncate_front(&cwd, inner.saturating_sub(11)), theme.text));
    }
    match app.status.mode.as_str() {
        "bypass" => rows.push(field("approval", "bypass: nothing is asked".into(), theme.error)),
        "" | "normal" => {}
        other => rows.push(field("approval", format!("{other} · shift+tab to change"), theme.text)),
    }
    rows.push(WLine::blank());
    rows.push(clip(
        vec![Seg::new("  /help for commands · ? for shortcuts · ctrl+d to exit", theme.faint)],
        inner,
    ));
    boxed(rows, bw, vec![], theme.accent_dim)
}
