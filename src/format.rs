//! ClickHouse-style `PrettyCompact` rendering for result sets.

use crate::result::QueryResult;

fn char_width(s: &str) -> usize {
    s.chars().count()
}

fn pad(s: &str, width: usize, right_align: bool) -> String {
    let fill = width.saturating_sub(char_width(s));
    if right_align {
        format!("{}{}", " ".repeat(fill), s)
    } else {
        format!("{}{}", s, " ".repeat(fill))
    }
}

/// Renders a query result as an ASCII/box-drawing table similar to
/// ClickHouse's `PrettyCompact` format. Numeric columns are right-aligned.
pub fn format_pretty(result: &QueryResult) -> String {
    if result.schema.is_empty() {
        return String::new();
    }
    let headers: Vec<String> = result
        .schema
        .iter()
        .map(|c| c.name.replace('\n', " "))
        .collect();
    let mut widths: Vec<usize> = headers.iter().map(|h| char_width(h)).collect();
    let cells: Vec<Vec<String>> = result
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .enumerate()
                .map(|(i, v)| {
                    let dtype = result.schema[i].dtype;
                    v.display_for(dtype).replace('\n', " ")
                })
                .collect()
        })
        .collect();
    for row in &cells {
        for (i, cell) in row.iter().enumerate() {
            if i < widths.len() {
                widths[i] = widths[i].max(char_width(cell));
            }
        }
    }

    let mut out = String::new();
    out.push('┌');
    for (i, header) in headers.iter().enumerate() {
        if i > 0 {
            out.push('┬');
        }
        out.push('─');
        out.push_str(header);
        let dashes = widths[i].saturating_sub(char_width(header)) + 1;
        for _ in 0..dashes {
            out.push('─');
        }
    }
    out.push_str("┐\n");

    for row in &cells {
        out.push('│');
        for (i, cell) in row.iter().enumerate() {
            if i > 0 {
                out.push('│');
            }
            let right_align = result.schema[i].dtype.is_numeric();
            out.push(' ');
            out.push_str(&pad(cell, widths[i], right_align));
            out.push(' ');
        }
        out.push_str("│\n");
    }

    out.push('└');
    for (i, width) in widths.iter().enumerate() {
        if i > 0 {
            out.push('┴');
        }
        for _ in 0..(width + 2) {
            out.push('─');
        }
    }
    out.push('┘');
    out
}
