//! Labelled screenshots (port of cli/src/snapshot/screenshot-labels.ts). Interactive elements are found from an
//! isolated world and the numbered markers are drawn onto the PNG in Rust, so nothing is ever added to the page.

use serde::{Deserialize, Serialize};

use crate::pixeldiff::Rgba;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Label {
    pub label: u32,
    pub role: String,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub context: Option<String>,
    /// CSS selector for the element (` >> ` crosses into an open shadow root).
    pub selector: String,
    /// Viewport CSS pixels: [x, y, width, height]; click at the center to hit the element.
    pub rect: [f64; 4],
}

#[derive(Deserialize)]
pub(crate) struct Found {
    pub labels: Vec<Label>,
}

/// Finds the visible interactive elements, at most `max`.
pub(crate) fn script(max: u32) -> String {
    browse_page::packaged::LABELS.call(&[max.into()])
}

// 5x7 glyphs, one row per string, "#" lit.
fn glyph(ch: char) -> Option<[&'static str; 7]> {
    Some(match ch {
        '0' => [" ### ", "#   #", "#  ##", "# # #", "##  #", "#   #", " ### "],
        '1' => ["  #  ", " ##  ", "  #  ", "  #  ", "  #  ", "  #  ", " ### "],
        '2' => [" ### ", "#   #", "    #", "   # ", "  #  ", " #   ", "#####"],
        '3' => ["#####", "   # ", "  #  ", "   # ", "    #", "#   #", " ### "],
        '4' => ["   # ", "  ## ", " # # ", "#  # ", "#####", "   # ", "   # "],
        '5' => ["#####", "#    ", "#### ", "    #", "    #", "#   #", " ### "],
        '6' => ["  ## ", " #   ", "#    ", "#### ", "#   #", "#   #", " ### "],
        '7' => ["#####", "    #", "   # ", "  #  ", " #   ", " #   ", " #   "],
        '8' => [" ### ", "#   #", "#   #", " ### ", "#   #", "#   #", " ### "],
        '9' => [" ### ", "#   #", "#   #", " ####", "    #", "   # ", " ##  "],
        _ => return None,
    })
}

/// Draws each label's number in a purple tag just above its element's top-left corner. `scale` is image pixels per
/// CSS pixel.
pub(crate) fn draw(image: &mut Rgba, labels: &[Label], scale: f64) {
    let (width, height) = (image.width as i64, image.height as i64);
    let mut fill = |x0: f64, y0: f64, w: f64, h: f64, [r, g, b]: [u8; 3]| {
        let (x_start, y_start) = ((x0.round() as i64).max(0), (y0.round() as i64).max(0));
        let (x_end, y_end) = (((x0 + w).round() as i64).min(width), ((y0 + h).round() as i64).min(height));
        for y in y_start..y_end {
            for x in x_start..x_end {
                let offset = ((y * width + x) * 4) as usize;
                image.data[offset..offset + 4].copy_from_slice(&[r, g, b, 255]);
            }
        }
    };
    let dot = (1.6 * scale).round().max(1.0);
    for label in labels {
        let glyphs: Vec<_> = label.label.to_string().chars().filter_map(glyph).collect();
        let text_width = glyphs.len() as f64 * 6.0 * dot - dot;
        let tag_height = 18.0 * scale;
        let tag_width = (18.0 * scale).max(text_width + 8.0 * scale);
        let x = label.rect[0].max(0.0) * scale;
        let y = (label.rect[1] - 18.0).max(0.0) * scale;
        fill(x, y, tag_width, tag_height, [0x7c, 0x3a, 0xed]);
        fill(x + scale, y + scale, tag_width - 2.0 * scale, tag_height - 2.0 * scale, [0xa7, 0x8b, 0xfa]);
        let mut pen_x = x + (tag_width - text_width) / 2.0;
        let pen_y = y + (tag_height - 7.0 * dot) / 2.0;
        for rows in glyphs {
            for (row_index, row) in rows.iter().enumerate() {
                for (column, cell) in row.chars().enumerate() {
                    if cell == '#' {
                        fill(pen_x + column as f64 * dot, pen_y + row_index as f64 * dot, dot, dot, [0x11, 0x18, 0x27]);
                    }
                }
            }
            pen_x += 6.0 * dot;
        }
    }
}
