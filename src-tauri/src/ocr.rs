use image::{imageops::FilterType, RgbaImage};
use serde::{Deserialize, Serialize};
use windows::core::{HSTRING, Result};
use windows::Globalization::Language;
use windows::Graphics::Imaging::{BitmapDecoder, BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Ocr::OcrEngine;
use windows::Storage::Streams::{DataWriter, InMemoryRandomAccessStream};

use crate::color::{color_distance, sample_rgb_pair};

pub fn get_available_ocr_languages() -> Vec<String> {
    let mut list = Vec::new();
    if let Ok(languages) = OcrEngine::AvailableRecognizerLanguages() {
        if let Ok(size) = languages.Size() {
            for i in 0..size {
                if let Ok(lang) = languages.GetAt(i) {
                    if let Ok(tag) = lang.LanguageTag() {
                        list.push(tag.to_string());
                    }
                }
            }
        }
    }
    list
}

/// Resolves the best OCR language tag given an optional explicit override and the target translation language.
pub fn resolve_ocr_language(explicit_lang: Option<&str>, target_lang: &str) -> Option<String> {
    let available = get_available_ocr_languages();
    resolve_ocr_language_from_list(explicit_lang, target_lang, &available)
}

pub fn resolve_ocr_language_from_list(
    explicit_lang: Option<&str>,
    target_lang: &str,
    available: &[String],
) -> Option<String> {
    if let Some(tag) = explicit_lang {
        let trimmed = tag.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }

    if available.is_empty() {
        return None;
    }

    let target_base = target_lang
        .split(['-', '_'])
        .next()
        .unwrap_or("")
        .to_lowercase();

    if target_base == "zh" {
        if let Some(en_us) = available.iter().find(|t| t.eq_ignore_ascii_case("en-US")) {
            return Some(en_us.clone());
        }
        if let Some(en_any) = available
            .iter()
            .find(|t| t.to_lowercase().starts_with("en-") || t.eq_ignore_ascii_case("en"))
        {
            return Some(en_any.clone());
        }
        if let Some(non_zh) = available
            .iter()
            .find(|t| !t.to_lowercase().starts_with("zh"))
        {
            return Some(non_zh.clone());
        }
    } else if !target_base.is_empty() {
        if let Some(diff) = available.iter().find(|t| {
            let base = t.split(['-', '_']).next().unwrap_or("").to_lowercase();
            base != target_base
        }) {
            return Some(diff.clone());
        }
    }

    None
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BoundingBox {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecognizedWord {
    pub text: String,
    pub rect: BoundingBox,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecognizedLine {
    pub text: String,
    pub rect: BoundingBox,
    pub words: Vec<RecognizedWord>,
    pub line_height: f32,
    pub line_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OcrScanResult {
    pub text: String,
    pub lines: Vec<RecognizedLine>,
}

fn median_f32(values: &mut [f32]) -> f32 {
    if values.is_empty() {
        return 0.0;
    }
    values.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mid = values.len() / 2;
    if values.len() % 2 == 1 {
        values[mid]
    } else {
        (values[mid - 1] + values[mid]) / 2.0
    }
}

fn is_allowed_leading_punctuation(ch: char) -> bool {
    matches!(
        ch,
        '$' | '€' | '¥' | '£' | '"' | '\'' | '(' | '[' | '{' | '「' | '『' | '（' | '【' | '/'
    )
}

fn has_suspicious_icon_symbol(text: &str) -> bool {
    let mut chars = text.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    let rest_has_non_alnum = chars.any(|c| !c.is_alphanumeric());
    if !first.is_alphanumeric() && !is_allowed_leading_punctuation(first) {
        return true;
    }
    if rest_has_non_alnum && !text.starts_with('/') {
        return true;
    }
    // Non-ASCII single character inside a multi-word line (e.g. "回" before "Model providers")
    if text.chars().count() <= 2 && !text.is_ascii() {
        return true;
    }
    false
}

/// Trims up to 2 leading misrecognized UI icon tokens (e.g. "@", "回", "Q.'", "-.+", "R")
/// separated by an unusually wide gap from the rest of the line.
pub fn trim_leading_icon_words(mut words: Vec<RecognizedWord>) -> Vec<RecognizedWord> {
    for _ in 0..2 {
        if words.len() < 2 {
            break;
        }
        let w0 = &words[0];
        let w1 = &words[1];
        let mut rest_heights: Vec<f32> = words[1..].iter().map(|w| w.rect.height).collect();
        let rest_h = median_f32(&mut rest_heights).max(1.0);
        let gap = w1.rect.x - (w0.rect.x + w0.rect.width);
        let char_count = w0.text.chars().count();

        if gap > rest_h * 0.65 && gap > 6.0 && char_count <= 3 {
            let taller_than_text = w0.rect.height > rest_h * 1.2;
            let suspicious_symbol = has_suspicious_icon_symbol(&w0.text);
            let isolated_single_char = char_count == 1 && gap > rest_h * 0.9;

            if taller_than_text || suspicious_symbol || isolated_single_char {
                words.remove(0);
                continue;
            }
        }
        break;
    }
    words
}

fn join_words_text(words: &[RecognizedWord]) -> String {
    let mut out = String::new();
    for w in words {
        let t = w.text.trim();
        if t.is_empty() {
            continue;
        }
        if out.is_empty() {
            out.push_str(t);
        } else {
            let prev_last = out.chars().last().unwrap_or(' ');
            let next_first = t.chars().next().unwrap_or(' ');
            if prev_last.is_ascii() || next_first.is_ascii() {
                out.push(' ');
            }
            out.push_str(t);
        }
    }
    out
}

fn compute_words_bbox(words: &[RecognizedWord]) -> Option<BoundingBox> {
    if words.is_empty() {
        return None;
    }
    let mut min_x = f32::MAX;
    let mut min_y = f32::MAX;
    let mut max_x = f32::MIN;
    let mut max_y = f32::MIN;

    for w in words {
        if w.rect.x < min_x {
            min_x = w.rect.x;
        }
        if w.rect.y < min_y {
            min_y = w.rect.y;
        }
        if w.rect.x + w.rect.width > max_x {
            max_x = w.rect.x + w.rect.width;
        }
        if w.rect.y + w.rect.height > max_y {
            max_y = w.rect.y + w.rect.height;
        }
    }

    Some(BoundingBox {
        x: min_x,
        y: min_y,
        width: (max_x - min_x).max(1.0),
        height: (max_y - min_y).max(1.0),
    })
}

/// Filters out meaningless noise lines such as isolated icon characters, pure numbers, or punctuation.
pub fn is_noise_line(text: &str, rect: &BoundingBox) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return true;
    }
    let has_letter = trimmed.chars().any(|c| c.is_alphabetic());
    if !has_letter {
        return true;
    }
    if trimmed.chars().count() == 1 && trimmed.is_ascii() && rect.width < 20.0 && rect.height < 20.0 {
        return true;
    }
    false
}

struct ParagraphBuilder {
    text: String,
    rect: BoundingBox,
    words: Vec<RecognizedWord>,
    first_line_x: f32,
    last_line_rect: BoundingBox,
    sum_line_height: f32,
    line_count: usize,
    bg_rgb: [u8; 3],
    fg_rgb: [u8; 3],
}

impl ParagraphBuilder {
    fn avg_line_height(&self) -> f32 {
        self.sum_line_height / (self.line_count.max(1) as f32)
    }

    fn into_recognized_line(self) -> RecognizedLine {
        let line_height = self.avg_line_height().max(1.0);
        RecognizedLine {
            text: self.text,
            rect: self.rect,
            words: self.words,
            line_height,
            line_count: self.line_count.max(1),
        }
    }
}

fn ends_with_strong_terminator(text: &str) -> bool {
    let trimmed = text.trim();
    trimmed.ends_with('.')
        || trimmed.ends_with('?')
        || trimmed.ends_with('!')
        || trimmed.ends_with('。')
        || trimmed.ends_with('！')
        || trimmed.ends_with('？')
        || trimmed.ends_with(':')
        || trimmed.ends_with('：')
}

fn is_short_tail_line(text: &str, width: f32, prev_width: f32) -> bool {
    if width >= prev_width * 0.45 {
        return false;
    }
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    let ends_sentence = ends_with_strong_terminator(trimmed);
    let starts_lowercase = trimmed
        .chars()
        .next()
        .map(|c| c.is_lowercase())
        .unwrap_or(false);
    ends_sentence || starts_lowercase
}

/// Intelligently merges lines that belong to the same sentence/paragraph using single-line height,
/// margin alignment, title protection, and (when an image is provided) foreground/background color similarity.
pub fn merge_lines_into_paragraphs(
    lines: Vec<RecognizedLine>,
    img: Option<&RgbaImage>,
) -> Vec<RecognizedLine> {
    if lines.is_empty() {
        return lines;
    }

    let mut builders: Vec<ParagraphBuilder> = Vec::new();

    for next_line in lines {
        if next_line.text.trim().is_empty() {
            continue;
        }

        let (next_bg, next_fg) = if let Some(image) = img {
            let pair = sample_rgb_pair(image, &next_line.rect);
            (pair.bg, pair.fg)
        } else {
            ([0, 0, 0], [0, 0, 0])
        };

        let mut matched_idx: Option<usize> = None;

        // Search backwards to support interleaved multi-column OCR ordering
        for i in (0..builders.len()).rev() {
            let prev = &builders[i];
            let prev_text = prev.text.trim();

            // 1. Sentence terminator stops merging
            if ends_with_strong_terminator(prev_text) {
                continue;
            }

            let prev_avg_h = prev.avg_line_height();
            let ref_h = prev_avg_h.max(next_line.rect.height).max(1.0);

            // 2. Vertical gap relative to single-line height (NOT cumulative paragraph height)
            let vertical_gap =
                next_line.rect.y - (prev.last_line_rect.y + prev.last_line_rect.height);
            if vertical_gap < -0.25 * ref_h || vertical_gap > 0.85 * ref_h {
                continue;
            }

            // 3. Single-line height similarity
            let height_ratio = prev_avg_h / next_line.rect.height.max(1.0);
            let max_ratio = if is_short_tail_line(
                &next_line.text,
                next_line.rect.width,
                prev.last_line_rect.width,
            ) {
                2.0
            } else {
                1.38
            };
            if height_ratio < 0.72 || height_ratio > max_ratio {
                continue;
            }

            // 4. Left margin alignment & horizontal overlap
            let left_diff = (prev.first_line_x - next_line.rect.x).abs();
            let x_overlap = (prev.rect.x + prev.rect.width)
                .min(next_line.rect.x + next_line.rect.width)
                - prev.rect.x.max(next_line.rect.x);
            if left_diff > (ref_h * 2.0).max(24.0) || x_overlap <= 0.0 {
                continue;
            }

            // 5. Title protection: a short 1-line title must not swallow a wide body line
            if prev.line_count == 1 && next_line.rect.width > prev.last_line_rect.width * 1.45 {
                continue;
            }

            // 6. Color consistency (prevents bright title + muted description merging)
            if img.is_some() {
                if color_distance(prev.fg_rgb, next_fg) > 50.0
                    || color_distance(prev.bg_rgb, next_bg) > 35.0
                {
                    continue;
                }
            }

            matched_idx = Some(i);
            break;
        }

        if let Some(idx) = matched_idx {
            let prev = &mut builders[idx];
            let is_hyphenated = prev.text.trim_end().ends_with('-');
            if is_hyphenated {
                let mut trimmed = prev.text.trim_end().trim_end_matches('-').to_string();
                trimmed.push_str(next_line.text.trim());
                prev.text = trimmed;
            } else {
                let prev_last_char = prev.text.trim_end().chars().last().unwrap_or(' ');
                let next_first_char = next_line.text.trim_start().chars().next().unwrap_or(' ');
                if prev_last_char.is_ascii() || next_first_char.is_ascii() {
                    prev.text = format!("{} {}", prev.text.trim(), next_line.text.trim());
                } else {
                    prev.text = format!("{}{}", prev.text.trim(), next_line.text.trim());
                }
            }

            let min_x = prev.rect.x.min(next_line.rect.x);
            let min_y = prev.rect.y.min(next_line.rect.y);
            let max_x =
                (prev.rect.x + prev.rect.width).max(next_line.rect.x + next_line.rect.width);
            let max_y =
                (prev.rect.y + prev.rect.height).max(next_line.rect.y + next_line.rect.height);

            prev.rect = BoundingBox {
                x: min_x,
                y: min_y,
                width: (max_x - min_x).max(1.0),
                height: (max_y - min_y).max(1.0),
            };
            prev.last_line_rect = next_line.rect.clone();
            prev.sum_line_height += if next_line.line_height > 0.0 {
                next_line.line_height
            } else {
                next_line.rect.height
            };
            prev.line_count += 1;
            prev.words.extend(next_line.words);
        } else {
            let lh = if next_line.line_height > 0.0 {
                next_line.line_height
            } else {
                next_line.rect.height
            };
            builders.push(ParagraphBuilder {
                first_line_x: next_line.rect.x,
                last_line_rect: next_line.rect.clone(),
                sum_line_height: lh,
                line_count: 1,
                bg_rgb: next_bg,
                fg_rgb: next_fg,
                text: next_line.text,
                rect: next_line.rect,
                words: next_line.words,
            });
        }
    }

    builders
        .into_iter()
        .map(ParagraphBuilder::into_recognized_line)
        .collect()
}

fn create_ocr_engine(lang_tag: Option<&str>) -> Result<OcrEngine> {
    if let Some(tag) = lang_tag {
        let lang = Language::CreateLanguage(&HSTRING::from(tag))?;
        if OcrEngine::IsLanguageSupported(&lang)? {
            return OcrEngine::TryCreateFromLanguage(&lang);
        }
    }
    OcrEngine::TryCreateFromUserProfileLanguages()
}

fn compute_upscale_factor(width: u32, height: u32) -> f32 {
    let max_dim = width.max(height);
    let desired: f32 = if max_dim <= 1400 {
        2.0
    } else if max_dim <= 2600 {
        1.5
    } else {
        1.0
    };

    if desired <= 1.0 || max_dim == 0 {
        return 1.0;
    }

    let max_ocr_dim = OcrEngine::MaxImageDimension().unwrap_or(10000) as f32;
    let clamped = desired.min(max_ocr_dim / (max_dim as f32));
    if clamped > 1.01 {
        clamped
    } else {
        1.0
    }
}

pub async fn recognize_rgba_image(
    rgba_bytes: &[u8],
    width: u32,
    height: u32,
    lang_tag: Option<&str>,
    target_lang: &str,
) -> Result<OcrScanResult> {
    let resolved_lang = resolve_ocr_language(lang_tag, target_lang);
    let engine = create_ocr_engine(resolved_lang.as_deref())?;

    let orig_img = RgbaImage::from_raw(width, height, rgba_bytes.to_vec());
    let upscale = compute_upscale_factor(width, height);

    let (ocr_w, ocr_h, mut bgra_bytes) = if upscale > 1.01 {
        if let Some(ref src) = orig_img {
            let new_w = ((width as f32) * upscale).round().max(1.0) as u32;
            let new_h = ((height as f32) * upscale).round().max(1.0) as u32;
            let resized = image::imageops::resize(src, new_w, new_h, FilterType::Triangle);
            (new_w, new_h, resized.into_raw())
        } else {
            (width, height, rgba_bytes.to_vec())
        }
    } else {
        (width, height, rgba_bytes.to_vec())
    };

    let actual_scale_x = (ocr_w as f32) / (width.max(1) as f32);
    let actual_scale_y = (ocr_h as f32) / (height.max(1) as f32);

    // Direct in-memory RGBA to BGRA swap
    for chunk in bgra_bytes.chunks_exact_mut(4) {
        chunk.swap(0, 2);
    }

    let bitmap = {
        let writer = DataWriter::new()?;
        writer.WriteBytes(&bgra_bytes)?;
        let buffer = writer.DetachBuffer()?;
        SoftwareBitmap::CreateCopyFromBuffer(
            &buffer,
            BitmapPixelFormat::Bgra8,
            ocr_w as i32,
            ocr_h as i32,
        )?
    };
    drop(bgra_bytes);

    let ocr_result = engine.RecognizeAsync(&bitmap)?.await?;
    let full_text = ocr_result.Text()?.to_string();

    let mut recognized_lines = Vec::new();
    let lines_view = ocr_result.Lines()?;
    let line_count = lines_view.Size()?;

    for i in 0..line_count {
        let line = lines_view.GetAt(i)?;
        let words_view = line.Words()?;
        let word_count = words_view.Size()?;

        let mut words = Vec::new();
        for j in 0..word_count {
            let word = words_view.GetAt(j)?;
            let word_text = word.Text()?.to_string();
            let rect = word.BoundingRect()?;

            words.push(RecognizedWord {
                text: word_text,
                rect: BoundingBox {
                    x: rect.X / actual_scale_x,
                    y: rect.Y / actual_scale_y,
                    width: (rect.Width / actual_scale_x).max(1.0),
                    height: (rect.Height / actual_scale_y).max(1.0),
                },
            });
        }

        let trimmed_words = trim_leading_icon_words(words);
        let Some(line_rect) = compute_words_bbox(&trimmed_words) else {
            continue;
        };
        let cleaned_text = join_words_text(&trimmed_words);
        if is_noise_line(&cleaned_text, &line_rect) {
            continue;
        }

        let line_height = line_rect.height.max(1.0);
        recognized_lines.push(RecognizedLine {
            text: cleaned_text,
            rect: line_rect,
            words: trimmed_words,
            line_height,
            line_count: 1,
        });
    }

    let merged_lines = merge_lines_into_paragraphs(recognized_lines, orig_img.as_ref());

    Ok(OcrScanResult {
        text: full_text,
        lines: merged_lines,
    })
}

pub async fn recognize_image_bytes(
    image_bytes: &[u8],
    lang_tag: Option<&str>,
    target_lang: &str,
) -> Result<OcrScanResult> {
    let resolved_lang = resolve_ocr_language(lang_tag, target_lang);
    let engine = create_ocr_engine(resolved_lang.as_deref())?;

    let stream = InMemoryRandomAccessStream::new()?;
    let writer = DataWriter::CreateDataWriter(&stream)?;
    writer.WriteBytes(image_bytes)?;
    writer.StoreAsync()?.await?;
    writer.DetachStream()?;
    stream.Seek(0)?;

    let decoder = BitmapDecoder::CreateAsync(&stream)?.await?;
    let bitmap = decoder.GetSoftwareBitmapAsync()?.await?;

    let ocr_result = engine.RecognizeAsync(&bitmap)?.await?;
    let full_text = ocr_result.Text()?.to_string();

    let mut recognized_lines = Vec::new();
    let lines_view = ocr_result.Lines()?;
    let line_count = lines_view.Size()?;

    for i in 0..line_count {
        let line = lines_view.GetAt(i)?;
        let words_view = line.Words()?;
        let word_count = words_view.Size()?;

        let mut words = Vec::new();
        for j in 0..word_count {
            let word = words_view.GetAt(j)?;
            let word_text = word.Text()?.to_string();
            let rect = word.BoundingRect()?;

            words.push(RecognizedWord {
                text: word_text,
                rect: BoundingBox {
                    x: rect.X,
                    y: rect.Y,
                    width: rect.Width,
                    height: rect.Height,
                },
            });
        }

        let trimmed_words = trim_leading_icon_words(words);
        let Some(line_rect) = compute_words_bbox(&trimmed_words) else {
            continue;
        };
        let cleaned_text = join_words_text(&trimmed_words);
        if is_noise_line(&cleaned_text, &line_rect) {
            continue;
        }

        let line_height = line_rect.height.max(1.0);
        recognized_lines.push(RecognizedLine {
            text: cleaned_text,
            rect: line_rect,
            words: trimmed_words,
            line_height,
            line_count: 1,
        });
    }

    let paragraph_lines = merge_lines_into_paragraphs(recognized_lines, None);

    Ok(OcrScanResult {
        text: full_text,
        lines: paragraph_lines,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    fn make_line(text: &str, x: f32, y: f32, width: f32, height: f32) -> RecognizedLine {
        RecognizedLine {
            text: text.to_string(),
            rect: BoundingBox {
                x,
                y,
                width,
                height,
            },
            words: vec![RecognizedWord {
                text: text.to_string(),
                rect: BoundingBox {
                    x,
                    y,
                    width,
                    height,
                },
            }],
            line_height: height,
            line_count: 1,
        }
    }

    #[test]
    fn test_resolve_ocr_language_from_list() {
        let available = vec!["zh-Hant-TW".to_string(), "en-US".to_string()];
        assert_eq!(
            resolve_ocr_language_from_list(None, "zh-TW", &available),
            Some("en-US".to_string())
        );
        assert_eq!(
            resolve_ocr_language_from_list(Some("zh-Hant-TW"), "zh-TW", &available),
            Some("zh-Hant-TW".to_string())
        );
        assert_eq!(
            resolve_ocr_language_from_list(None, "en", &available),
            Some("zh-Hant-TW".to_string())
        );
    }

    #[test]
    fn test_merges_three_line_paragraph_including_short_tail() {
        let lines = vec![
            make_line(
                "Connect to Azure DevOps repositories, make code changes, and view, create, and manage pull",
                273.0,
                201.0,
                540.0,
                13.0,
            ),
            make_line("requests.", 273.0, 221.0, 51.0, 12.0),
        ];
        let merged = merge_lines_into_paragraphs(lines, None);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].line_count, 2);
        assert!((merged[0].line_height - 12.5).abs() < 0.1);

        let lines3 = vec![
            make_line(
                "this on. Local models may not use the same safety filters as GitHub Copilot-provided models and",
                273.0,
                71.0,
                554.0,
                13.0,
            ),
            make_line(
                "may be more susceptible to malicious instructions, especially when actions are automatically",
                273.0,
                91.0,
                528.0,
                13.0,
            ),
            make_line("approved.", 273.0, 110.0, 57.0, 13.0),
        ];
        let merged3 = merge_lines_into_paragraphs(lines3, None);
        assert_eq!(merged3.len(), 1);
        assert_eq!(merged3[0].line_count, 3);
        assert!((merged3[0].line_height - 13.0).abs() < 0.01);
        assert!(merged3[0].text.ends_with("approved."));
    }

    #[test]
    fn test_merges_short_lowercase_tail_with_no_ascenders() {
        let lines = vec![
            make_line(
                "Bring core GitHub views into the app so they can be deep-linked to and feel familiar to the web",
                274.0,
                504.0,
                545.0,
                13.0,
            ),
            make_line("version.", 273.0, 526.0, 44.0, 7.0),
        ];
        let merged = merge_lines_into_paragraphs(lines, None);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].line_count, 2);
        assert!(merged[0].text.ends_with("version."));
    }

    #[test]
    fn test_title_protection_prevents_merging_title_into_description() {
        let lines = vec![
            make_line("Azure DevOps integration", 273.0, 182.0, 148.0, 13.0),
            make_line(
                "Connect to Azure DevOps repositories, make code changes, and view, create, and manage pull",
                273.0,
                201.0,
                540.0,
                13.0,
            ),
            make_line("requests.", 273.0, 222.0, 51.0, 12.0),
        ];
        let merged = merge_lines_into_paragraphs(lines, None);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].text, "Azure DevOps integration");
        assert_eq!(merged[1].line_count, 2);
    }

    #[test]
    fn test_color_protection_splits_bright_title_and_muted_body() {
        let bg = [40, 42, 46];
        let mut img = RgbaImage::from_pixel(600, 100, Rgba([bg[0], bg[1], bg[2], 255]));
        // White title line at y=20..33
        for x in 20..180 {
            img.put_pixel(x, 26, Rgba([245, 245, 245, 255]));
        }
        // Gray body line at y=39..52
        for x in 20..200 {
            img.put_pixel(x, 45, Rgba([150, 155, 165, 255]));
        }

        let lines = vec![
            make_line("Use bundled git", 20.0, 20.0, 160.0, 13.0),
            make_line("Use the git binary shipped", 20.0, 39.0, 180.0, 13.0),
        ];
        let merged = merge_lines_into_paragraphs(lines, Some(&img));
        assert_eq!(merged.len(), 2);
    }

    #[test]
    fn test_trim_leading_icon_words_and_noise_filter() {
        let words = vec![
            RecognizedWord {
                text: "Q.'".to_string(),
                rect: BoundingBox {
                    x: 35.0,
                    y: 284.0,
                    width: 14.0,
                    height: 14.0,
                },
            },
            RecognizedWord {
                text: "Voice".to_string(),
                rect: BoundingBox {
                    x: 59.0,
                    y: 286.0,
                    width: 32.0,
                    height: 10.0,
                },
            },
            RecognizedWord {
                text: "dictation".to_string(),
                rect: BoundingBox {
                    x: 95.0,
                    y: 286.0,
                    width: 49.0,
                    height: 10.0,
                },
            },
        ];
        let cleaned = trim_leading_icon_words(words);
        assert_eq!(cleaned.len(), 2);
        assert_eq!(join_words_text(&cleaned), "Voice dictation");

        assert!(is_noise_line(
            "x",
            &BoundingBox {
                x: 900.0,
                y: 35.0,
                width: 10.0,
                height: 10.0
            }
        ));
        assert!(is_noise_line(
            "3",
            &BoundingBox {
                x: 30.0,
                y: 30.0,
                width: 28.0,
                height: 28.0
            }
        ));
        assert!(!is_noise_line(
            "Themes",
            &BoundingBox {
                x: 58.0,
                y: 222.0,
                width: 46.0,
                height: 10.0
            }
        ));
    }
}
