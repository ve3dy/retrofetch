//! Rich-compatible Unicode box-drawing table renderer and console width helpers.
//!
//! Produces `HEAVY_HEAD` Unicode tables with proportional column collapsing and
//! word wrapping matching Rich's `Table` output across both TTY and 80-column pipes.

use std::io::IsTerminal;

use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Cell horizontal alignment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Justify {
    Left,
    Center,
    Right,
}

/// Column configuration for [`RichTable`].
#[derive(Debug, Clone)]
pub struct ColumnSpec {
    pub header: String,
    pub justify: Justify,
    pub no_wrap: bool,
}

impl ColumnSpec {
    pub fn new(header: impl Into<String>, justify: Justify, no_wrap: bool) -> Self {
        Self {
            header: header.into(),
            justify,
            no_wrap,
        }
    }
}

/// Determine the console width used for table layout and wrapping.
///
/// Matches Rich's `Console`: respects `COLUMNS` when valid, falls back to
/// terminal size when stdout is a TTY, and defaults to 80 otherwise.
pub fn console_width() -> usize {
    if let Ok(raw) = std::env::var("COLUMNS")
        && let Ok(parsed) = raw.trim().parse::<usize>()
        && parsed > 0
    {
        return parsed;
    }
    if std::io::stdout().is_terminal()
        && let Ok((cols, _)) = crossterm::terminal::size()
        && cols > 0
    {
        return usize::from(cols);
    }
    80
}

/// Soft-wrap a single line of text at `width` columns on word boundaries,
/// matching Rich's `Console.print` word wrap behavior.
pub fn wrap_console_line(text: &str, width: usize) -> Vec<String> {
    if width == 0 || text.is_empty() {
        return vec![text.to_string()];
    }
    let breaks = divide_line(text, width, true);
    if breaks.is_empty() {
        return vec![text.to_string()];
    }
    let mut lines = Vec::with_capacity(breaks.len() + 1);
    let mut start = 0usize;
    for pos in breaks {
        let mut piece = text[start..pos].to_string();
        // Match Rich's `Text.rstrip_end(width)`: strip trailing spaces only when exceeding `width`.
        while piece.width() > width && piece.ends_with(' ') {
            piece.pop();
        }
        lines.push(piece);
        start = pos;
    }
    let mut tail = text[start..].to_string();
    while tail.width() > width && tail.ends_with(' ') {
        tail.pop();
    }
    lines.push(tail);
    lines
}

/// Print a plain status line soft-wrapped to the active console width.
pub fn print_wrapped(text: &str) {
    let width = console_width();
    for line in wrap_console_line(text, width) {
        println!("{line}");
    }
}

/// Split `text` into `(byte_start, byte_end, slice)` chunks matching Rich's `\s*\S+\s*`.
fn words(text: &str) -> Vec<(usize, usize, &str)> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut pos = 0usize;
    while pos < len {
        let start = pos;
        let mut iter = text[pos..].char_indices().peekable();
        // Leading whitespace
        while let Some(&(_, ch)) = iter.peek() {
            if ch.is_whitespace() {
                iter.next();
            } else {
                break;
            }
        }
        // Must consume at least one non-whitespace char to match `\s*\S+\s*`
        let mut saw_non_ws = false;
        while let Some(&(_, ch)) = iter.peek() {
            if !ch.is_whitespace() {
                saw_non_ws = true;
                iter.next();
            } else {
                break;
            }
        }
        if !saw_non_ws {
            break;
        }
        // Trailing whitespace
        while let Some(&(_, ch)) = iter.peek() {
            if ch.is_whitespace() {
                iter.next();
            } else {
                break;
            }
        }
        let end = match iter.peek() {
            Some(&(rel, _)) => pos + rel,
            None => len,
        };
        out.push((start, end, &text[start..end]));
        pos = end;
    }
    out
}

fn chop_cells(text: &str, width: usize) -> Vec<String> {
    if width == 0 {
        return vec![text.to_string()];
    }
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut current_w = 0usize;
    for ch in text.chars() {
        let ch_w = ch.width().unwrap_or(0);
        if current_w + ch_w > width && !current.is_empty() {
            lines.push(std::mem::take(&mut current));
            current_w = 0;
        }
        current.push(ch);
        current_w += ch_w;
    }
    if !current.is_empty() || lines.is_empty() {
        lines.push(current);
    }
    lines
}

/// Byte offsets at which `text` should break to fit within `width` display cells.
fn divide_line(text: &str, width: usize, fold: bool) -> Vec<usize> {
    let mut break_positions = Vec::new();
    let mut cell_offset = 0usize;

    for (mut start, _end, word) in words(text) {
        let word_trimmed_w = word.trim_end().width();
        let word_full_w = word.width();
        if width.saturating_sub(cell_offset) >= word_trimmed_w {
            cell_offset += word_full_w;
        } else if word_trimmed_w > width {
            if fold {
                let folded = chop_cells(word, width);
                let last_idx = folded.len().saturating_sub(1);
                for (i, piece) in folded.into_iter().enumerate() {
                    if start > 0 {
                        break_positions.push(start);
                    }
                    if i == last_idx {
                        cell_offset = piece.width();
                    } else {
                        start += piece.len();
                    }
                }
            } else {
                if start > 0 {
                    break_positions.push(start);
                }
                cell_offset = word_full_w;
            }
        } else if cell_offset > 0 && start > 0 {
            break_positions.push(start);
            cell_offset = word_full_w;
        }
    }
    break_positions
}

/// Wrap a single table cell string to `width` cells using Rich's default `overflow="ellipsis"`.
fn wrap_cell(text: &str, width: usize, no_wrap: bool) -> Vec<String> {
    if width == 0 {
        return vec![String::new()];
    }
    let mut out = Vec::new();
    for raw_line in text.split('\n') {
        if no_wrap || raw_line.width() <= width {
            out.push(truncate_cells_ellipsis(raw_line, width));
            continue;
        }
        let breaks = divide_line(raw_line, width, false);
        if breaks.is_empty() {
            out.push(truncate_cells_ellipsis(raw_line, width));
            continue;
        }
        let mut start = 0usize;
        for pos in breaks {
            let piece = raw_line[start..pos].trim_end();
            out.push(truncate_cells_ellipsis(piece, width));
            start = pos;
        }
        let tail = raw_line[start..].trim_end();
        out.push(truncate_cells_ellipsis(tail, width));
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

fn truncate_cells_ellipsis(text: &str, max_cells: usize) -> String {
    if text.width() <= max_cells {
        return text.to_string();
    }
    if max_cells == 0 {
        return String::new();
    }
    if max_cells == 1 {
        return "…".to_string();
    }
    let budget = max_cells - 1;
    let mut out = String::new();
    let mut w = 0usize;
    for ch in text.chars() {
        let cw = ch.width().unwrap_or(0);
        if w + cw > budget {
            break;
        }
        out.push(ch);
        w += cw;
    }
    out.push('…');
    out
}

/// Exact Rich `ratio_reduce` using banker's rounding (`round_ties_even`).
fn ratio_reduce(
    total: usize,
    ratios: &[usize],
    maximums: &[usize],
    values: &[usize],
) -> Vec<usize> {
    let adj_ratios: Vec<usize> = ratios
        .iter()
        .zip(maximums.iter())
        .map(|(&r, &m)| if m > 0 { r } else { 0 })
        .collect();
    let mut total_ratio: usize = adj_ratios.iter().sum();
    if total_ratio == 0 {
        return values.to_vec();
    }
    let mut total_remaining = total;
    let mut result = Vec::with_capacity(values.len());
    for ((&ratio, &maximum), &value) in adj_ratios.iter().zip(maximums.iter()).zip(values.iter()) {
        if ratio > 0 && total_ratio > 0 {
            let exact = (ratio as f64) * (total_remaining as f64) / (total_ratio as f64);
            let rounded = exact.round_ties_even() as usize;
            let distributed = maximum.min(rounded);
            result.push(value.saturating_sub(distributed));
            total_remaining = total_remaining.saturating_sub(distributed);
            total_ratio = total_ratio.saturating_sub(ratio);
        } else {
            result.push(value);
        }
    }
    result
}

/// Exact Rich `Table._collapse_widths`.
fn collapse_widths(mut widths: Vec<usize>, wrapable: &[bool], max_width: usize) -> Vec<usize> {
    let mut total_width: usize = widths.iter().sum();
    let mut excess_width = total_width.saturating_sub(max_width);
    if wrapable.iter().any(|&w| w) {
        while total_width > 0 && excess_width > 0 {
            let max_column = widths
                .iter()
                .zip(wrapable.iter())
                .filter_map(|(&w, &allow)| allow.then_some(w))
                .max()
                .unwrap_or(0);
            let second_max_column = widths
                .iter()
                .zip(wrapable.iter())
                .map(|(&w, &allow)| if allow && w != max_column { w } else { 0 })
                .max()
                .unwrap_or(0);
            let column_difference = max_column.saturating_sub(second_max_column);
            let ratios: Vec<usize> = widths
                .iter()
                .zip(wrapable.iter())
                .map(|(&w, &allow)| usize::from(w == max_column && allow))
                .collect();
            if ratios.iter().all(|&r| r == 0) || column_difference == 0 {
                break;
            }
            let max_reduce = vec![excess_width.min(column_difference); widths.len()];
            widths = ratio_reduce(excess_width, &ratios, &max_reduce, &widths);
            total_width = widths.iter().sum();
            excess_width = total_width.saturating_sub(max_width);
        }
    }
    widths
}

fn pad_cell(text: &str, width: usize, justify: Justify) -> String {
    let cell_w = text.width();
    if cell_w >= width {
        return text.to_string();
    }
    let pad = width - cell_w;
    match justify {
        Justify::Left => format!("{text}{}", " ".repeat(pad)),
        Justify::Right => format!("{}{text}", " ".repeat(pad)),
        Justify::Center => {
            let left = pad / 2;
            let right = pad - left;
            format!("{}{text}{}", " ".repeat(left), " ".repeat(right))
        }
    }
}

/// Unicode `HEAVY_HEAD` table mirroring Rich's `Table`.
#[derive(Debug, Clone)]
pub struct RichTable {
    title: Option<String>,
    columns: Vec<ColumnSpec>,
    rows: Vec<Vec<String>>,
}

impl RichTable {
    pub fn new(title: Option<impl Into<String>>, columns: Vec<ColumnSpec>) -> Self {
        Self {
            title: title.map(Into::into),
            columns,
            rows: Vec::new(),
        }
    }

    pub fn add_row(&mut self, row: Vec<String>) {
        self.rows.push(row);
    }

    fn measure_column(&self, col_idx: usize, max_width: usize) -> usize {
        if max_width == 0 {
            return 0;
        }
        let pad = 2usize; // 1 space left + 1 space right
        let mut max_w = self.columns[col_idx].header.width() + pad;
        for row in &self.rows {
            if let Some(cell) = row.get(col_idx) {
                let cell_max = cell
                    .split('\n')
                    .map(UnicodeWidthStr::width)
                    .max()
                    .unwrap_or(0);
                max_w = max_w.max(cell_max + pad);
            }
        }
        max_w.min(max_width)
    }

    fn calculate_widths(&self, max_console_width: usize) -> Vec<usize> {
        let ncols = self.columns.len();
        if ncols == 0 {
            return Vec::new();
        }
        let borders = ncols + 1;
        let max_inner = max_console_width.saturating_sub(borders);

        let mut widths: Vec<usize> = (0..ncols)
            .map(|i| self.measure_column(i, max_inner).max(1))
            .collect();

        let mut table_width: usize = widths.iter().sum();
        if table_width > max_inner {
            let wrapable: Vec<bool> = self.columns.iter().map(|c| !c.no_wrap).collect();
            widths = collapse_widths(widths, &wrapable, max_inner);
            table_width = widths.iter().sum();
            if table_width > max_inner {
                let excess = table_width - max_inner;
                let ones = vec![1usize; ncols];
                widths = ratio_reduce(excess, &ones, &widths, &widths);
            }
            // Re-measure each column clamped to its allocated width (matches Rich)
            widths = widths
                .into_iter()
                .enumerate()
                .map(|(i, w)| self.measure_column(i, w))
                .collect();
        }
        widths
    }

    /// Render the table into a multi-line string (without trailing newline).
    pub fn render(&self, max_console_width: usize) -> String {
        let inner_widths = self.calculate_widths(max_console_width);
        let ncols = self.columns.len();
        if ncols == 0 {
            return String::new();
        }
        let total_width: usize = inner_widths.iter().sum::<usize>() + ncols + 1;
        let mut lines = Vec::new();

        if let Some(title) = &self.title {
            lines.push(pad_cell(title, total_width, Justify::Center));
        }

        // Top border: ┏━━━┳━━━┓
        let mut top = String::with_capacity(total_width * 3);
        top.push('┏');
        for (i, &w) in inner_widths.iter().enumerate() {
            if i > 0 {
                top.push('┳');
            }
            for _ in 0..w {
                top.push('━');
            }
        }
        top.push('┓');
        lines.push(top);

        // Header row(s)
        let header_wrapped: Vec<Vec<String>> = self
            .columns
            .iter()
            .zip(inner_widths.iter())
            .map(|(col, &w)| wrap_cell(&col.header, w.saturating_sub(2), col.no_wrap))
            .collect();
        let header_height = header_wrapped.iter().map(Vec::len).max().unwrap_or(1);
        for line_idx in 0..header_height {
            let mut row_line = String::new();
            row_line.push('┃');
            for (col_idx, &w) in inner_widths.iter().enumerate() {
                let text_w = w.saturating_sub(2);
                let text = header_wrapped[col_idx]
                    .get(line_idx)
                    .map(String::as_str)
                    .unwrap_or("");
                row_line.push(' ');
                row_line.push_str(&pad_cell(text, text_w, Justify::Left));
                row_line.push(' ');
                row_line.push('┃');
            }
            lines.push(row_line);
        }

        // Header separator: ┡━━━╇━━━┩
        let mut sep = String::with_capacity(total_width * 3);
        sep.push('┡');
        for (i, &w) in inner_widths.iter().enumerate() {
            if i > 0 {
                sep.push('╇');
            }
            for _ in 0..w {
                sep.push('━');
            }
        }
        sep.push('┩');
        lines.push(sep);

        // Body rows
        for row in &self.rows {
            let cell_lines: Vec<Vec<String>> = (0..ncols)
                .map(|i| {
                    let raw = row.get(i).map(String::as_str).unwrap_or("");
                    wrap_cell(
                        raw,
                        inner_widths[i].saturating_sub(2),
                        self.columns[i].no_wrap,
                    )
                })
                .collect();
            let row_height = cell_lines.iter().map(Vec::len).max().unwrap_or(1);
            for line_idx in 0..row_height {
                let mut out = String::new();
                out.push('│');
                for col_idx in 0..ncols {
                    let text_w = inner_widths[col_idx].saturating_sub(2);
                    let text = cell_lines[col_idx]
                        .get(line_idx)
                        .map(String::as_str)
                        .unwrap_or("");
                    out.push(' ');
                    out.push_str(&pad_cell(text, text_w, self.columns[col_idx].justify));
                    out.push(' ');
                    out.push('│');
                }
                lines.push(out);
            }
        }

        // Bottom border: └───┴───┘
        let mut bot = String::with_capacity(total_width * 3);
        bot.push('└');
        for (i, &w) in inner_widths.iter().enumerate() {
            if i > 0 {
                bot.push('┴');
            }
            for _ in 0..w {
                bot.push('─');
            }
        }
        bot.push('┘');
        lines.push(bot);

        lines.join("\n")
    }
}
