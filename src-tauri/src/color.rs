use image::RgbaImage;
use serde::{Deserialize, Serialize};
use crate::ocr::BoundingBox;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ColorScheme {
    pub bg_color: String,
    pub text_color: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SampledRgb {
    pub bg: [u8; 3],
    pub fg: [u8; 3],
}

/// Calculates Euclidean RGB color distance between two RGB triples.
pub fn color_distance(a: [u8; 3], b: [u8; 3]) -> f32 {
    let dr = a[0] as f32 - b[0] as f32;
    let dg = a[1] as f32 - b[1] as f32;
    let db = a[2] as f32 - b[2] as f32;
    (dr * dr + dg * dg + db * db).sqrt()
}

fn channel_median(values: &mut [u8]) -> u8 {
    if values.is_empty() {
        return 255;
    }
    values.sort_unstable();
    let mid = values.len() / 2;
    if values.len() % 2 == 1 {
        values[mid]
    } else {
        ((values[mid - 1] as u16 + values[mid] as u16) / 2) as u8
    }
}

fn rgb_median(pixels: &[[u8; 3]]) -> [u8; 3] {
    if pixels.is_empty() {
        return [255, 255, 255];
    }
    let mut rs: Vec<u8> = pixels.iter().map(|p| p[0]).collect();
    let mut gs: Vec<u8> = pixels.iter().map(|p| p[1]).collect();
    let mut bs: Vec<u8> = pixels.iter().map(|p| p[2]).collect();
    [
        channel_median(&mut rs),
        channel_median(&mut gs),
        channel_median(&mut bs),
    ]
}

fn perceived_luminance(rgb: [u8; 3]) -> f64 {
    0.299 * (rgb[0] as f64) + 0.587 * (rgb[1] as f64) + 0.114 * (rgb[2] as f64)
}

fn srgb_channel_to_linear(c: u8) -> f64 {
    let v = (c as f64) / 255.0;
    if v <= 0.04045 {
        v / 12.92
    } else {
        ((v + 0.055) / 1.055).powf(2.4)
    }
}

fn relative_luminance(rgb: [u8; 3]) -> f64 {
    0.2126 * srgb_channel_to_linear(rgb[0])
        + 0.7152 * srgb_channel_to_linear(rgb[1])
        + 0.0722 * srgb_channel_to_linear(rgb[2])
}

fn contrast_ratio(a: [u8; 3], b: [u8; 3]) -> f64 {
    let la = relative_luminance(a);
    let lb = relative_luminance(b);
    let (lighter, darker) = if la >= lb { (la, lb) } else { (lb, la) };
    (lighter + 0.05) / (darker + 0.05)
}

/// Boosts foreground contrast against background while preserving hue as much as possible.
fn ensure_contrast(fg: [u8; 3], bg: [u8; 3]) -> [u8; 3] {
    const MIN_CONTRAST: f64 = 3.5;
    if contrast_ratio(fg, bg) >= MIN_CONTRAST {
        return fg;
    }

    let bg_is_dark = perceived_luminance(bg) <= 130.0;
    let target = if bg_is_dark {
        [243u8, 244u8, 246u8]
    } else {
        [17u8, 24u8, 39u8]
    };

    // Gradually blend fg toward the high-contrast target while preserving hue
    for step in 1..=10 {
        let t = (step as f64) * 0.1;
        let candidate = [
            ((fg[0] as f64) * (1.0 - t) + (target[0] as f64) * t).round() as u8,
            ((fg[1] as f64) * (1.0 - t) + (target[1] as f64) * t).round() as u8,
            ((fg[2] as f64) * (1.0 - t) + (target[2] as f64) * t).round() as u8,
        ];
        if contrast_ratio(candidate, bg) >= MIN_CONTRAST {
            return candidate;
        }
    }

    target
}

/// Samples pixels around the border of a bounding box using channel medians for the background,
/// and samples high-contrast stroke center pixels inside the box for the foreground text color.
pub fn sample_rgb_pair(img: &RgbaImage, rect: &BoundingBox) -> SampledRgb {
    let img_w = img.width() as i32;
    let img_h = img.height() as i32;
    if img_w <= 0 || img_h <= 0 {
        return SampledRgb {
            bg: [255, 255, 255],
            fg: [17, 24, 39],
        };
    }

    let x0 = (rect.x.floor() as i32).clamp(0, img_w - 1);
    let y0 = (rect.y.floor() as i32).clamp(0, img_h - 1);
    let x1 = ((rect.x + rect.width).ceil() as i32).clamp(0, img_w - 1);
    let y1 = ((rect.y + rect.height).ceil() as i32).clamp(0, img_h - 1);

    // 1. Sample outer border ring (padding 2..=3 px) and use median to ignore dividers/icons
    let mut border_pixels: Vec<[u8; 3]> = Vec::new();
    for pad in 2..=3 {
        let top_y = (y0 - pad).clamp(0, img_h - 1);
        let bottom_y = (y1 + pad).clamp(0, img_h - 1);
        for x in x0..=x1 {
            let pt = img.get_pixel(x as u32, top_y as u32);
            border_pixels.push([pt[0], pt[1], pt[2]]);
            let pb = img.get_pixel(x as u32, bottom_y as u32);
            border_pixels.push([pb[0], pb[1], pb[2]]);
        }

        let left_x = (x0 - pad).clamp(0, img_w - 1);
        let right_x = (x1 + pad).clamp(0, img_w - 1);
        for y in y0..=y1 {
            let pl = img.get_pixel(left_x as u32, y as u32);
            border_pixels.push([pl[0], pl[1], pl[2]]);
            let pr = img.get_pixel(right_x as u32, y as u32);
            border_pixels.push([pr[0], pr[1], pr[2]]);
        }
    }

    let bg = if border_pixels.is_empty() {
        [255, 255, 255]
    } else {
        rgb_median(&border_pixels)
    };

    // 2. Sample foreground stroke center pixels inside the box
    let box_w = (x1 - x0 + 1).max(1);
    let box_h = (y1 - y0 + 1).max(1);
    let stride = if box_w * box_h > 15_000 { 2 } else { 1 };

    let mut contrasted: Vec<(f32, [u8; 3])> = Vec::new();
    let mut y = y0;
    while y <= y1 {
        let mut x = x0;
        while x <= x1 {
            let p = img.get_pixel(x as u32, y as u32);
            let rgb = [p[0], p[1], p[2]];
            let dist = color_distance(rgb, bg);
            if dist > 25.0 {
                contrasted.push((dist, rgb));
            }
            x += stride;
        }
        y += stride;
    }

    let fg = if contrasted.len() >= 3 {
        contrasted.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
        let top_count = (contrasted.len() / 5).max(1).min(contrasted.len());
        let top_pixels: Vec<[u8; 3]> = contrasted[..top_count].iter().map(|(_, rgb)| *rgb).collect();
        rgb_median(&top_pixels)
    } else if perceived_luminance(bg) > 130.0 {
        [17, 24, 39]
    } else {
        [243, 244, 246]
    };

    SampledRgb { bg, fg }
}

/// Samples background & foreground colors for a bounding box and returns CSS `rgb(...)` strings.
pub fn sample_colors(img: &RgbaImage, rect: &BoundingBox) -> ColorScheme {
    let pair = sample_rgb_pair(img, rect);
    let fg = ensure_contrast(pair.fg, pair.bg);

    ColorScheme {
        bg_color: format!("rgb({}, {}, {})", pair.bg[0], pair.bg[1], pair.bg[2]),
        text_color: format!("rgb({}, {}, {})", fg[0], fg[1], fg[2]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    fn make_solid_image(w: u32, h: u32, bg: [u8; 3]) -> RgbaImage {
        RgbaImage::from_pixel(w, h, Rgba([bg[0], bg[1], bg[2], 255]))
    }

    #[test]
    fn test_median_background_resists_border_noise() {
        let mut img = make_solid_image(60, 40, [40, 42, 46]);
        // Draw bright divider lines along part of top border (noise)
        for x in 10..20 {
            img.put_pixel(x, 8, Rgba([255, 255, 255, 255]));
        }
        // Draw crisp white text pixels inside [12..48, 12..28]
        for x in 16..40 {
            img.put_pixel(x, 20, Rgba([240, 242, 245, 255]));
            img.put_pixel(x, 21, Rgba([240, 242, 245, 255]));
        }

        let rect = BoundingBox {
            x: 12.0,
            y: 12.0,
            width: 36.0,
            height: 16.0,
        };
        let pair = sample_rgb_pair(&img, &rect);
        assert_eq!(pair.bg, [40, 42, 46]);
        assert_eq!(pair.fg, [240, 242, 245]);

        let scheme = sample_colors(&img, &rect);
        assert_eq!(scheme.bg_color, "rgb(40, 42, 46)");
        assert_eq!(scheme.text_color, "rgb(240, 242, 245)");
    }

    #[test]
    fn test_distinguishes_bright_title_vs_muted_subtitle() {
        let bg = [40, 42, 46];
        let mut img = make_solid_image(100, 60, bg);

        // Title block with bright white text
        for x in 20..60 {
            img.put_pixel(x, 16, Rgba([245, 245, 245, 255]));
        }
        // Subtitle block with muted gray text
        for x in 20..80 {
            img.put_pixel(x, 40, Rgba([156, 163, 175, 255]));
        }

        let title_pair = sample_rgb_pair(
            &img,
            &BoundingBox {
                x: 15.0,
                y: 12.0,
                width: 50.0,
                height: 10.0,
            },
        );
        let sub_pair = sample_rgb_pair(
            &img,
            &BoundingBox {
                x: 15.0,
                y: 36.0,
                width: 70.0,
                height: 10.0,
            },
        );

        assert!(color_distance(title_pair.fg, sub_pair.fg) > 60.0);
        assert_eq!(title_pair.fg, [245, 245, 245]);
        assert_eq!(sub_pair.fg, [156, 163, 175]);
    }

    #[test]
    fn test_low_contrast_foreground_is_boosted() {
        let bg = [40, 42, 46];
        let mut img = make_solid_image(60, 40, bg);
        // Very dim gray stroke inside box (dist ~ 35, contrast < 3.5)
        for x in 15..45 {
            img.put_pixel(x, 20, Rgba([75, 77, 81, 255]));
        }

        let rect = BoundingBox {
            x: 12.0,
            y: 12.0,
            width: 36.0,
            height: 16.0,
        };
        let pair = sample_rgb_pair(&img, &rect);
        assert!(contrast_ratio(pair.fg, pair.bg) < 3.5);

        let scheme = sample_colors(&img, &rect);
        assert!(scheme.bg_color.starts_with("rgb("));
        assert!(!scheme.bg_color.contains("rgba("));
        // Boosted color should be much lighter than [75, 77, 81]
        assert_ne!(scheme.text_color, "rgb(75, 77, 81)");
    }
}
