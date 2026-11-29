use crate::errors::{OcrError, Result};

pub struct CtcDecoder {
    characters: Vec<char>,
}

impl CtcDecoder {
    /// Initializes CTC decoder with a character dictionary.
    /// Index 0 is reserved for CTC blank symbol.
    pub fn new(dictionary_chars: Vec<char>) -> Self {
        let mut characters = Vec::with_capacity(dictionary_chars.len() + 1);
        characters.push(' '); // blank token placeholder
        characters.extend(dictionary_chars);
        Self { characters }
    }

    /// Default French + English alphanumeric and punctuation dictionary.
    pub fn default_latin() -> Self {
        let alphabet = " 0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ"
            .to_string()
            + "àâéèêëîïôùûüçœæÀÂÉÈÊËÎÏÔÙÛÜÇŒÆ"
            + "!\"#$%&'()*+,-./:;<=>?@[\\]^_`{|}~€$£°";
        Self::new(alphabet.chars().collect())
    }

    /// Decodes a 2D matrix of shape `[timesteps, num_classes]` into (text, confidence).
    pub fn decode_greedy(&self, probabilities: &[Vec<f32>]) -> (String, f32) {
        if probabilities.is_empty() {
            return (String::new(), 0.0);
        }

        let mut decoded_text = String::new();
        let mut last_index: usize = 0;
        let mut total_confidence = 0.0f32;
        let mut char_count = 0;

        for timestep in probabilities {
            if timestep.is_empty() {
                continue;
            }

            // Find argmax
            let mut max_idx = 0;
            let mut max_prob = timestep[0];
            for (idx, &prob) in timestep.iter().enumerate() {
                if prob > max_prob {
                    max_prob = prob;
                    max_idx = idx;
                }
            }

            // CTC rules:
            // 0 is blank
            // Repeated characters are collapsed unless separated by blank
            if max_idx != 0 && max_idx != last_index {
                if let Some(&ch) = self.characters.get(max_idx) {
                    decoded_text.push(ch);
                    total_confidence += max_prob;
                    char_count += 1;
                }
            }
            last_index = max_idx;
        }

        let avg_confidence = if char_count > 0 {
            total_confidence / char_count as f32
        } else {
            0.0
        };

        (decoded_text, avg_confidence)
    }
}

use crate::models::{BoundingBox, Character, Word};
use crate::preprocessing::Preprocessor;
use crate::font_data::FONT_TEMPLATES;
use image::{DynamicImage, GenericImageView};

pub struct GlyphClassifier;

impl Default for GlyphClassifier {
    fn default() -> Self {
        Self
    }
}

impl GlyphClassifier {
    pub fn new() -> Self {
        Self
    }

    /// Classifies an 8x16 normalized binary glyph with geometric & structural context.
    pub fn classify_glyph(
        &self,
        bitmap: [u8; 16],
        gw: u32,
        gh: u32,
        line_h: u32,
        y_in_line: u32,
        row_sums: &[u32],
        rightmost_col: u32,
        top_row_w: u32,
        bottom_row_w: u32,
    ) -> (char, f32) {
        let aspect = gw as f32 / gh.max(1) as f32;

        // Count connected components (clusters of non-zero rows)
        let mut clusters = Vec::new();
        let mut in_c = false;
        let mut sz = 0u32;
        for &v in row_sums {
            if v > 0 {
                if !in_c {
                    in_c = true;
                    sz = 1;
                } else {
                    sz += 1;
                }
            } else if in_c {
                in_c = false;
                clusters.push(sz);
            }
        }
        if in_c {
            clusters.push(sz);
        }

        // 1. Colon (:) vs Letter (i)
        if clusters.len() == 2 && gw <= (line_h * 35 / 100).max(6) {
            let c0 = clusters[0];
            let c1 = clusters[1];
            let gap = gh.saturating_sub(c0 + c1);
            // Colon: two small dots of similar height separated by a large gap
            if c0 <= (gh * 35 / 100).max(5) && c1 <= (gh * 35 / 100).max(5) && gap >= (gh * 30 / 100).max(4) {
                return (':', 0.98);
            }
            // Letter 'i': top dot is small, bottom stem is long
            if c0 <= (gh * 30 / 100).max(4) && c1 >= (gh * 50 / 100).max(6) {
                return ('i', 0.98);
            }
        }

        // 2. Punctuation: dot, dash, comma
        if gh <= (line_h / 3).max(7) && gw <= (line_h / 3).max(7) {
            if y_in_line >= line_h / 2 {
                return ('.', 0.95);
            }
        }
        if gh <= (line_h * 45 / 100).max(8) && aspect >= 1.3 {
            return ('-', 0.95);
        }
        if gh <= (line_h / 2).max(9) && aspect >= 0.5 && aspect <= 1.3 && y_in_line >= line_h / 2 {
            return (',', 0.95);
        }

        // 3. Single vertical stroke: 't' vs '1' vs 'l'
        if clusters.len() == 1 && gh >= (line_h * 65 / 100).max(11) && gw <= (line_h * 45 / 100).max(7) {
            // Letter 't': horizontal crossbar around row 2..5 and rightmost column has few pixels
            let mut cross_row = None;
            for r in 2..std::cmp::min(6, gh.saturating_sub(3) as usize) {
                if row_sums[r] >= gw.saturating_sub(1) && row_sums[r] >= 4 {
                    cross_row = Some(r);
                    break;
                }
            }
            if let Some(r) = cross_row {
                let mid_idx = std::cmp::min(r + 4, gh.saturating_sub(2) as usize);
                let top_w = row_sums[0];
                let mid_w = row_sums[mid_idx];
                if rightmost_col <= (gh * 45 / 100) && top_w <= (gw / 2) && mid_w <= (gw / 2 + 1) {
                    return ('t', 0.96);
                }
            }

            // Digit '1': top-left diagonal serif, and rightmost column is full stem
            if gw >= 4 && rightmost_col >= (gh * 70 / 100) {
                let r3 = std::cmp::min(3, gh.saturating_sub(1) as usize);
                if row_sums[0] < row_sums[r3] {
                    return ('1', 0.95);
                }
            }

            // Lowercase 'l': narrow uniform vertical bar
            if gw <= 3 {
                return ('l', 0.95);
            }
        }

        let mut best_char = '?';
        let mut best_score = 0.0f32;

        for &(ch, tmpl) in FONT_TEMPLATES {
            // Skip punctuation in general template matching if glyph is large
            if (ch == '.' || ch == '-' || ch == '_' || ch == ',') && gh > line_h / 2 {
                continue;
            }

            let mut inter = 0u32;
            let mut uni = 0u32;
            for r in 0..16 {
                inter += (bitmap[r] & tmpl[r]).count_ones();
                uni += (bitmap[r] | tmpl[r]).count_ones();
            }
            let score = if uni > 0 { inter as f32 / uni as f32 } else { 0.0 };
            if score > best_score {
                best_score = score;
                best_char = ch;
            }
        }

        // Distinction between 7 and z
        if (best_char == 'z' || best_char == 'Z')
            && (bottom_row_w as f32) <= (gw as f32 * 0.40)
            && (top_row_w as f32) >= (gw as f32 * 0.60)
        {
            best_char = '7';
        }

        let confidence = (best_score * 1.5).clamp(0.40, 0.99);
        (best_char, confidence)
    }

    /// Segments and recognizes all words and characters in a cropped text line image.
    pub fn recognize_line(&self, line_img: &DynamicImage) -> (String, Vec<Word>, f32) {
        let (w, h) = line_img.dimensions();
        if w < 4 || h < 4 {
            return (String::new(), Vec::new(), 0.0);
        }

        let gray = line_img.to_luma8();
        let otsu_t = Preprocessor::calculate_otsu_threshold(&gray);

        // Polarity determination
        let mut light_cnt = 0u64;
        let mut dark_cnt = 0u64;
        for pixel in gray.pixels() {
            if pixel[0] >= otsu_t {
                light_cnt += 1;
            } else {
                dark_cnt += 1;
            }
        }
        let is_light_bg = light_cnt >= dark_cnt;

        let text_thresh = if is_light_bg {
            (otsu_t as u32 * 68 / 100).max(40) as u8
        } else {
            (otsu_t as u32 + (255 - otsu_t as u32) * 32 / 100).min(220) as u8
        };

        // Vertical projection profile
        let min_col_activity = (h / 12).max(2);
        let mut col_activity = vec![0u32; w as usize];
        for x in 0..w {
            let mut count = 0u32;
            for y in 0..h {
                let p = gray.get_pixel(x, y)[0];
                let is_text = if is_light_bg { p < text_thresh } else { p >= text_thresh };
                if is_text {
                    count += 1;
                }
            }
            if count >= min_col_activity {
                col_activity[x as usize] = count;
            }
        }

        // Segment contiguous glyph columns
        let mut glyph_segments = Vec::new();
        let mut in_glyph = false;
        let mut gx0 = 0u32;

        for x in 0..w {
            let active = col_activity[x as usize] > 0;
            if active && !in_glyph {
                in_glyph = true;
                gx0 = x;
            } else if !active && in_glyph {
                in_glyph = false;
                let gw = x - gx0;
                if gw >= 1 {
                    glyph_segments.push((gx0, x));
                }
            }
        }
        if in_glyph {
            let gw = w - gx0;
            if gw >= 1 {
                glyph_segments.push((gx0, w));
            }
        }

        if glyph_segments.is_empty() {
            return (String::new(), Vec::new(), 0.0);
        }

        // Check if this line is just a divider line (width > 40% of page and only 1 segment)
        if glyph_segments.len() == 1 && (glyph_segments[0].1 - glyph_segments[0].0) >= (w * 8 / 10) {
            return ("------------------------------".to_string(), Vec::new(), 0.95);
        }

        let mut words = Vec::new();
        let mut current_word_chars = Vec::new();
        let mut current_word_text = String::new();
        let mut line_text = String::new();
        let mut total_conf = 0.0f32;
        let mut total_chars = 0usize;

        let space_threshold = ((h as f32) * 0.42).max(7.0) as u32;

        for i in 0..glyph_segments.len() {
            let (x0, x1) = glyph_segments[i];

            // If wide divider segment embedded in text
            if (x1 - x0) >= (w * 6 / 10) {
                line_text.push_str("--------------------");
                continue;
            }

            // Detect space before this glyph
            if i > 0 {
                let prev_x1 = glyph_segments[i - 1].1;
                if (x0.saturating_sub(prev_x1)) >= space_threshold {
                    if !current_word_chars.is_empty() {
                        let w_min_x = current_word_chars.first().unwrap().bounding_box.as_ref().map(|b| b.x).unwrap_or(0.0);
                        let w_max_x = current_word_chars.last().unwrap().bounding_box.as_ref().map(|b| b.x + b.width).unwrap_or(0.0);
                        let word_conf = current_word_chars.iter().filter_map(|c| c.confidence).sum::<f32>() / current_word_chars.len() as f32;
                        words.push(Word {
                            text: current_word_text.clone(),
                            confidence: Some(word_conf),
                            bounding_box: Some(BoundingBox::new(w_min_x, 0.0, w_max_x - w_min_x, h as f64)),
                            polygon: None,
                            characters: current_word_chars.clone(),
                        });
                        current_word_chars.clear();
                        current_word_text.clear();
                        line_text.push(' ');
                    }
                }
            }

            // Determine vertical extent of this glyph tightly
            let mut min_y = h;
            let mut max_y = 0;
            for y in 0..h {
                for x in x0..x1 {
                    let p = gray.get_pixel(x, y)[0];
                    let is_text = if is_light_bg { p < text_thresh } else { p >= text_thresh };
                    if is_text {
                        if y < min_y { min_y = y; }
                        if y > max_y { max_y = y; }
                    }
                }
            }
            if max_y <= min_y {
                min_y = 0;
                max_y = h;
            }

            let gw = (x1 - x0).max(1);
            let gh = (max_y - min_y + 1).max(1);

            // Compute structural features
            let mut row_sums = vec![0u32; gh as usize];
            let mut rightmost_col = 0u32;
            let mut top_row_w = 0u32;
            let mut bottom_row_w = 0u32;

            for y in min_y..=max_y {
                let r_idx = (y - min_y) as usize;
                for x in x0..x1 {
                    let p = gray.get_pixel(x, y)[0];
                    let is_text = if is_light_bg { p < text_thresh } else { p >= text_thresh };
                    if is_text {
                        if r_idx < gh as usize {
                            row_sums[r_idx] += 1;
                        }
                        if x == x1.saturating_sub(1) {
                            rightmost_col += 1;
                        }
                        if r_idx == 0 {
                            top_row_w += 1;
                        }
                        if r_idx == (gh.saturating_sub(1) as usize) {
                            bottom_row_w += 1;
                        }
                    }
                }
            }

            // Normalize glyph to 8x16 binary matrix
            let mut bitmap = [0u8; 16];
            for row in 0..16 {
                let src_y = min_y + (row * gh / 16);
                let mut row_byte = 0u8;
                for col in 0..8 {
                    let src_x = x0 + (col * gw / 8);
                    let p = gray.get_pixel(src_x.min(w - 1), src_y.min(h - 1))[0];
                    let is_text = if is_light_bg { p < text_thresh } else { p >= text_thresh };
                    if is_text {
                        row_byte |= 1 << (7 - col);
                    }
                }
                bitmap[row] = row_byte;
            }

            let (ch, conf) = self.classify_glyph(
                bitmap,
                gw,
                gh,
                h,
                min_y,
                &row_sums,
                rightmost_col,
                top_row_w,
                bottom_row_w,
            );
            let char_bbox = BoundingBox::new(x0 as f64, min_y as f64, (x1 - x0) as f64, (max_y - min_y + 1) as f64);

            let character = Character {
                text: ch.to_string(),
                confidence: Some(conf),
                bounding_box: Some(char_bbox),
            };

            current_word_chars.push(character);
            current_word_text.push(ch);
            line_text.push(ch);
            total_conf += conf;
            total_chars += 1;
        }

        // Flush last word
        if !current_word_chars.is_empty() {
            let w_min_x = current_word_chars.first().unwrap().bounding_box.as_ref().map(|b| b.x).unwrap_or(0.0);
            let w_max_x = current_word_chars.last().unwrap().bounding_box.as_ref().map(|b| b.x + b.width).unwrap_or(0.0);
            let word_conf = current_word_chars.iter().filter_map(|c| c.confidence).sum::<f32>() / current_word_chars.len() as f32;
            words.push(Word {
                text: current_word_text,
                confidence: Some(word_conf),
                bounding_box: Some(BoundingBox::new(w_min_x, 0.0, w_max_x - w_min_x, h as f64)),
                polygon: None,
                characters: current_word_chars,
            });
        }

        // Contextual post-processing on line_text and words (digits vs letters, casing)
        let chars_vec: Vec<char> = line_text.chars().collect();
        let mut fixed_chars = Vec::with_capacity(chars_vec.len());
        for i in 0..chars_vec.len() {
            let c = chars_vec[i];
            let prev_c = if i > 0 { chars_vec[i - 1] } else { ' ' };
            let next_c = if i + 1 < chars_vec.len() { chars_vec[i + 1] } else { ' ' };
            let prev_is_digit = prev_c.is_ascii_digit() || prev_c == '-' || prev_c == '+' || prev_c == ':' || prev_c == '€' || prev_c == '$';
            let next_is_digit = next_c.is_ascii_digit() || next_c == '-' || next_c == '+' || next_c == ':' || next_c == '€' || next_c == '$' || next_c == ',' || next_c == '.';
            let prev_is_lower = prev_c.is_ascii_lowercase();
            let next_is_lower = next_c.is_ascii_lowercase();

            if (c == 'o' || c == 'O' || c == 'D') && (prev_is_digit || next_is_digit) {
                fixed_chars.push('0');
            } else if (c == 'z' || c == 'Z') && (prev_is_digit || next_is_digit) {
                fixed_chars.push('7');
            } else if (c == 's' || c == 'S') && prev_is_digit && next_is_digit {
                fixed_chars.push('5');
            } else if c == 'c' && prev_c.is_ascii_uppercase() && next_c.is_ascii_uppercase() {
                fixed_chars.push('C');
            } else if c == 'V' && prev_is_lower && next_is_lower {
                fixed_chars.push('v');
            } else if c == '1' && prev_is_lower && next_is_lower {
                fixed_chars.push('l');
            } else if c == '0' && prev_is_lower && next_is_lower {
                fixed_chars.push('o');
            } else if c == '5' && prev_is_lower && next_is_lower {
                fixed_chars.push('s');
            } else {
                fixed_chars.push(c);
            }
        }
        let clean_line_text: String = fixed_chars.into_iter().collect();

        // Synchronize word texts with cleaned line text
        let clean_words_vec: Vec<&str> = clean_line_text.split_whitespace().collect();
        for (w_idx, w_str) in clean_words_vec.into_iter().enumerate() {
            if w_idx < words.len() {
                words[w_idx].text = w_str.to_string();
            }
        }

        let avg_conf = if total_chars > 0 { total_conf / total_chars as f32 } else { 0.0 };
        (clean_line_text, words, avg_conf)
    }
}

pub use crate::font_data::FONT_TEMPLATES;
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ctc_decoding_basic() {
        let decoder = CtcDecoder::default_latin();
        // Construct synthetic logits for "a", blank, "a"
        // Let's find index of 'a'
        let a_idx = decoder.characters.iter().position(|&c| c == 'a').unwrap();

        let num_classes = decoder.characters.len();
        let mut frame_a = vec![0.01f32; num_classes];
        frame_a[a_idx] = 0.98;

        let mut frame_blank = vec![0.01f32; num_classes];
        frame_blank[0] = 0.99; // blank

        // Sequence: a, a, blank, a -> "aa"
        let probs = vec![
            frame_a.clone(),
            frame_a.clone(),
            frame_blank.clone(),
            frame_a.clone(),
        ];

        let (text, conf) = decoder.decode_greedy(&probs);
        assert_eq!(text, "aa");
        assert!(conf > 0.9);
    }

    #[test]
    fn test_ctc_decoding_french_accents() {
        let decoder = CtcDecoder::default_latin();
        let e_idx = decoder.characters.iter().position(|&c| c == 'é').unwrap();
        let num_classes = decoder.characters.len();

        let mut frame_e = vec![0.01f32; num_classes];
        frame_e[e_idx] = 0.95;

        let probs = vec![frame_e];
        let (text, conf) = decoder.decode_greedy(&probs);
        assert_eq!(text, "é");
        assert!(conf > 0.9);
    }
}
