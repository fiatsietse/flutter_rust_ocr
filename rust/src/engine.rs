use std::collections::VecDeque;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::time::Instant;
use image::metadata::Orientation;
use image::{imageops, DynamicImage, GenericImageView, ImageDecoder, ImageReader, RgbImage};
use rten::{Model, ValueView};
use rten_tensor::prelude::*;
use rten_tensor::Tensor;

use crate::errors::{OcrError, Result};
use crate::models::{Block, BoundingBox, Character, Line, OcrResult, Page, Point, Word};
use crate::preprocessing::PreprocessingMode;
use crate::quality::{QualityAnalyzer, QualityReport};

const LATIN_DICT: &str = include_str!("ppocr_latin_dict.txt");

/// Decodes image bytes and applies any embedded EXIF orientation transform.
pub fn decode_image_with_exif(bytes: &[u8]) -> image::ImageResult<DynamicImage> {
    let mut decoder = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()?
        .into_decoder()?;
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut img = DynamicImage::from_decoder(decoder)?;
    img.apply_orientation(orientation);
    Ok(img)
}

fn build_latin_alphabet() -> Vec<String> {
    let mut alphabet = Vec::with_capacity(504);
    alphabet.push(String::new()); // Index 0 reserved for CTC blank
    for line in LATIN_DICT.lines() {
        alphabet.push(line.to_string());
    }
    alphabet.push(" ".to_string());
    alphabet
}

struct PaddleModels {
    det: Model,
    rec: Model,
    alphabet: Vec<String>,
}

pub struct EngineConfig {
    pub languages: Vec<String>,
    pub confidence_threshold: f32,
    pub max_threads: usize,
    pub preprocessing_mode: PreprocessingMode,
    pub custom_models_path: Option<String>,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            languages: vec!["fr".to_string(), "en".to_string()],
            confidence_threshold: 0.5,
            max_threads: 4,
            preprocessing_mode: PreprocessingMode::Automatic,
            custom_models_path: None,
        }
    }
}

pub struct OcrEngine {
    config: EngineConfig,
    models: Option<PaddleModels>,
}

impl OcrEngine {
    /// Creates an engine and attempts to locate default ONNX models on disk.
    pub fn new(config: EngineConfig) -> Self {
        let models = Self::try_load_from_disk(&config).ok();
        Self { config, models }
    }

    /// Creates an engine using in-memory ONNX detection and recognition models.
    pub fn from_model_bytes(
        config: EngineConfig,
        detection_bytes: Vec<u8>,
        recognition_bytes: Vec<u8>,
    ) -> Result<Self> {
        let det = Model::load(detection_bytes)
            .map_err(|e| OcrError::InferenceError(format!("Failed to load detection model: {e}")))?;
        let rec = Model::load(recognition_bytes)
            .map_err(|e| OcrError::InferenceError(format!("Failed to load recognition model: {e}")))?;

        Ok(Self {
            config,
            models: Some(PaddleModels {
                det,
                rec,
                alphabet: build_latin_alphabet(),
            }),
        })
    }

    /// Creates an engine using ONNX detection and recognition model files on disk.
    pub fn from_model_files(
        config: EngineConfig,
        det_path: &Path,
        rec_path: &Path,
    ) -> Result<Self> {
        let det = Model::load_file(det_path).map_err(|e| {
            OcrError::ModelNotFound(format!("{} ({})", det_path.display(), e))
        })?;
        let rec = Model::load_file(rec_path).map_err(|e| {
            OcrError::ModelNotFound(format!("{} ({})", rec_path.display(), e))
        })?;

        Ok(Self {
            config,
            models: Some(PaddleModels {
                det,
                rec,
                alphabet: build_latin_alphabet(),
            }),
        })
    }

    pub fn has_models_loaded(&self) -> bool {
        self.models.is_some()
    }

    fn try_load_from_disk(config: &EngineConfig) -> Result<PaddleModels> {
        let mut candidate_dirs: Vec<PathBuf> = Vec::new();
        if let Some(ref custom) = config.custom_models_path {
            candidate_dirs.push(PathBuf::from(custom));
        }
        candidate_dirs.push(PathBuf::from("assets/models"));
        candidate_dirs.push(PathBuf::from("../assets/models"));
        candidate_dirs.push(PathBuf::from("rust/assets/models"));

        for dir in candidate_dirs {
            let det_path = dir.join("text-detection.onnx");
            let rec_path = dir.join("text-recognition.onnx");
            if det_path.exists() && rec_path.exists() {
                let det = Model::load_file(&det_path).map_err(|e| {
                    OcrError::InferenceError(format!("Failed to load {}: {e}", det_path.display()))
                })?;
                let rec = Model::load_file(&rec_path).map_err(|e| {
                    OcrError::InferenceError(format!("Failed to load {}: {e}", rec_path.display()))
                })?;
                return Ok(PaddleModels {
                    det,
                    rec,
                    alphabet: build_latin_alphabet(),
                });
            }
        }

        Err(OcrError::ModelNotFound(
            "text-detection.onnx / text-recognition.onnx not found".to_string(),
        ))
    }

    pub fn analyze_quality(&self, img: &DynamicImage) -> QualityReport {
        QualityAnalyzer::analyze(img)
    }

    pub fn recognize(&self, img: &DynamicImage) -> Result<OcrResult> {
        let start = Instant::now();
        let (width, height) = img.dimensions();

        // Run ocrs neural OCR pipeline directly on RGB pixels
        let blocks = self.run_pipeline(img)?;

        let full_text = blocks
            .iter()
            .map(|b| b.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");

        let duration = start.elapsed().as_millis() as u64;

        let page = Page {
            page_number: 1,
            width,
            height,
            text: full_text.clone(),
            blocks: blocks.clone(),
        };

        let conf = if !blocks.is_empty() {
            let total: f32 = blocks.iter().filter_map(|b| b.confidence).sum();
            Some(total / blocks.len() as f32)
        } else {
            None
        };

        Ok(OcrResult {
            text: full_text,
            confidence: conf,
            processing_time_ms: duration,
            image_width: width,
            image_height: height,
            blocks,
            pages: vec![page],
        })
    }

    pub fn recognize_region(
        &self,
        img: &DynamicImage,
        x: f64,
        y: f64,
        w: f64,
        h: f64,
    ) -> Result<OcrResult> {
        let (img_w, img_h) = img.dimensions();

        if x < 0.0 || y < 0.0 || w <= 0.0 || h <= 0.0 || (x + w) > img_w as f64 || (y + h) > img_h as f64 {
            return Err(OcrError::InvalidRegion(x, y, w, h));
        }

        let cropped = img.crop_imm(x as u32, y as u32, w as u32, h as u32);
        self.recognize(&cropped)
    }

    fn run_pipeline(&self, img: &DynamicImage) -> Result<Vec<Block>> {
        let models = self.models.as_ref().ok_or_else(|| {
            OcrError::ModelNotFound(
                "Modèles OCR non chargés (text-detection.onnx / text-recognition.onnx)".to_string(),
            )
        })?;

        let (width, height) = img.dimensions();
        if width == 0 || height == 0 {
            return Ok(Vec::new());
        }

        let rgb = img.to_rgb8();
        let (det_input, nh, nw) = prepare_det_tensor(&rgb);
        let det_view = ValueView::from_shape([1, 3, nh, nw], &det_input)
            .map_err(|e| OcrError::InferenceError(format!("Invalid det input tensor: {e}")))?;

        let det_val = models
            .det
            .run_one(det_view.into(), None)
            .map_err(|e| OcrError::InferenceError(format!("Detection inference failed: {e}")))?;
        let det_tensor: Tensor<f32> = det_val
            .into_tensor::<f32>()
            .ok_or_else(|| OcrError::InferenceError("Detection output is not f32".to_string()))?;

        let prob_map = det_tensor.to_vec();
        if prob_map.len() < nh * nw {
            return Err(OcrError::InferenceError(
                "Unexpected detection probability map size".to_string(),
            ));
        }

        let mut boxes = extract_oriented_boxes(&prob_map[..nh * nw], nh, nw, width, height);
        if boxes.is_empty() {
            return Ok(Vec::new());
        }

        let px_dx = width as f32 / nw as f32;
        let px_dy = height as f32 / nh as f32;
        let (mut g_ux, mut g_uy) = regularize_box_angles(&mut boxes, px_dx, px_dy);
        resolve_reading_direction(
            &models.rec,
            &models.alphabet,
            &rgb,
            &mut boxes,
            &mut g_ux,
            &mut g_uy,
        )?;

        let min_conf = self.config.confidence_threshold.max(0.65);
        let grouped_lines = group_oriented_boxes_into_lines(boxes, g_ux, g_uy);
        let mut blocks = Vec::new();

        for line_boxes in grouped_lines {
            let mut recognized_boxes: Vec<(OrientedBox, String, f32)> = Vec::new();
            for bx in line_boxes {
                let (txt, conf) = recognize_oriented_box(&models.rec, &models.alphabet, &rgb, &bx)?;
                let trimmed = txt.trim().to_string();
                if !trimmed.is_empty() && conf >= min_conf {
                    recognized_boxes.push((bx, trimmed, conf));
                }
            }
            if recognized_boxes.is_empty() {
                continue;
            }

            let block_idx = blocks.len() + 1;
            blocks.push(build_line_block(block_idx, recognized_boxes));
        }

        Ok(blocks)
    }
}

struct OrientedBox {
    cx: f32,
    cy: f32,
    ux: f32,
    uy: f32,
    len: f32,
    thick: f32,
    pts: Vec<(f32, f32)>,
}

impl OrientedBox {
    fn reproject(&mut self, ux: f32, uy: f32, px_dx: f32, px_dy: f32) {
        self.ux = ux;
        self.uy = uy;
        let vx = -uy;
        let vy = ux;

        let mut u_min = f32::INFINITY;
        let mut u_max = f32::NEG_INFINITY;
        let mut v_min = f32::INFINITY;
        let mut v_max = f32::NEG_INFINITY;

        for &(x, y) in &self.pts {
            let pu = x * ux + y * uy;
            let pv = x * vx + y * vy;
            u_min = u_min.min(pu);
            u_max = u_max.max(pu);
            v_min = v_min.min(pv);
            v_max = v_max.max(pv);
        }

        let span_u = (u_max - u_min) + px_dx.abs().max(px_dy.abs());
        let span_v = (v_max - v_min) + px_dx.abs().max(px_dy.abs());
        let pad_v = (span_v * 0.55).max(4.0);
        let pad_u = (span_v * 0.65).max(5.0);

        let u_mid = 0.5 * (u_min + u_max);
        let v_mid = 0.5 * (v_min + v_max);
        self.cx = u_mid * ux + v_mid * vx;
        self.cy = u_mid * uy + v_mid * vy;
        self.len = (span_u + 2.0 * pad_u).max(6.0);
        self.thick = (span_v + 2.0 * pad_v).max(4.0);
    }

    fn bounds(&self) -> [f64; 4] {
        let vx = -self.uy;
        let vy = self.ux;
        let hu = 0.5 * self.len;
        let hv = 0.5 * self.thick;

        let corners = [
            (self.cx - hu * self.ux - hv * vx, self.cy - hu * self.uy - hv * vy),
            (self.cx + hu * self.ux - hv * vx, self.cy + hu * self.uy - hv * vy),
            (self.cx + hu * self.ux + hv * vx, self.cy + hu * self.uy + hv * vy),
            (self.cx - hu * self.ux + hv * vx, self.cy - hu * self.uy + hv * vy),
        ];

        let mut min_x = f64::INFINITY;
        let mut min_y = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut max_y = f64::NEG_INFINITY;
        for &(x, y) in &corners {
            min_x = min_x.min(x as f64);
            min_y = min_y.min(y as f64);
            max_x = max_x.max(x as f64);
            max_y = max_y.max(y as f64);
        }
        [min_x, min_y, max_x, max_y]
    }
}

fn prepare_det_tensor(rgb: &RgbImage) -> (Vec<f32>, usize, usize) {
    let (width, height) = rgb.dimensions();
    let max_dim = width.max(height) as f32;
    let mut scale = (1280.0 / max_dim).min(1.0);
    if max_dim < 640.0 {
        scale = (960.0 / max_dim).min(2.0);
    }
    let nw = (((width as f32 * scale) / 32.0).ceil() as u32 * 32).max(32);
    let nh = (((height as f32 * scale) / 32.0).ceil() as u32 * 32).max(32);

    let resized = imageops::resize(rgb, nw, nh, imageops::FilterType::CatmullRom);
    let nw_usize = nw as usize;
    let nh_usize = nh as usize;
    let hw = nh_usize * nw_usize;

    let mut data = vec![0.0f32; 3 * hw];
    let mean = [0.485f32, 0.456, 0.406];
    let std = [0.229f32, 0.224, 0.225];
    let raw = resized.as_raw();

    for idx in 0..hw {
        let r = raw[idx * 3] as f32 / 255.0;
        let g = raw[idx * 3 + 1] as f32 / 255.0;
        let b = raw[idx * 3 + 2] as f32 / 255.0;
        // PaddleOCR models expect BGR channel order
        data[idx] = (b - mean[0]) / std[0];
        data[hw + idx] = (g - mean[1]) / std[1];
        data[2 * hw + idx] = (r - mean[2]) / std[2];
    }

    (data, nh_usize, nw_usize)
}

fn extract_oriented_boxes(
    prob_map: &[f32],
    nh: usize,
    nw: usize,
    orig_w: u32,
    orig_h: u32,
) -> Vec<OrientedBox> {
    let det_thresh = 0.35f32;
    let scale_x = orig_w as f32 / nw as f32;
    let scale_y = orig_h as f32 / nh as f32;
    let mut visited = vec![false; nh * nw];
    let mut boxes = Vec::new();
    let mut queue = VecDeque::new();

    for y in 0..nh {
        for x in 0..nw {
            let start_idx = y * nw + x;
            if visited[start_idx] || prob_map[start_idx] <= det_thresh {
                continue;
            }
            visited[start_idx] = true;
            queue.push_back((y, x));

            let mut pts = Vec::new();
            while let Some((cy, cx)) = queue.pop_front() {
                pts.push(((cx as f32 + 0.5) * scale_x, (cy as f32 + 0.5) * scale_y));

                if cy > 0 {
                    let ni = (cy - 1) * nw + cx;
                    if !visited[ni] && prob_map[ni] > det_thresh {
                        visited[ni] = true;
                        queue.push_back((cy - 1, cx));
                    }
                }
                if cy + 1 < nh {
                    let ni = (cy + 1) * nw + cx;
                    if !visited[ni] && prob_map[ni] > det_thresh {
                        visited[ni] = true;
                        queue.push_back((cy + 1, cx));
                    }
                }
                if cx > 0 {
                    let ni = cy * nw + (cx - 1);
                    if !visited[ni] && prob_map[ni] > det_thresh {
                        visited[ni] = true;
                        queue.push_back((cy, cx - 1));
                    }
                }
                if cx + 1 < nw {
                    let ni = cy * nw + (cx + 1);
                    if !visited[ni] && prob_map[ni] > det_thresh {
                        visited[ni] = true;
                        queue.push_back((cy, cx + 1));
                    }
                }
            }

            if pts.len() < 12 {
                continue;
            }

            let n = pts.len() as f32;
            let cx_m = pts.iter().map(|p| p.0).sum::<f32>() / n;
            let cy_m = pts.iter().map(|p| p.1).sum::<f32>() / n;
            let mut sxx = 0.0f32;
            let mut syy = 0.0f32;
            let mut sxy = 0.0f32;
            for &(px, py) in &pts {
                let dx = px - cx_m;
                let dy = py - cy_m;
                sxx += dx * dx;
                syy += dy * dy;
                sxy += dx * dy;
            }

            let theta = 0.5 * (2.0 * sxy).atan2(sxx - syy);
            let mut ux = theta.cos();
            let mut uy = theta.sin();

            let mut bx = OrientedBox {
                cx: 0.0,
                cy: 0.0,
                ux,
                uy,
                len: 0.0,
                thick: 0.0,
                pts,
            };
            bx.reproject(ux, uy, scale_x, scale_y);

            // Ensure primary axis u always aligns with the longer dimension
            if bx.thick > bx.len {
                std::mem::swap(&mut ux, &mut uy);
                uy = -uy;
                bx.reproject(ux, uy, scale_x, scale_y);
            }

            if bx.len >= 8.0 && bx.thick >= 4.0 {
                boxes.push(bx);
            }
        }
    }

    boxes
}

/// Computes the global dominant text angle via double-angle averaging and snaps
/// noisy short/square boxes to the document reading axis.
fn regularize_box_angles(boxes: &mut [OrientedBox], px_dx: f32, px_dy: f32) -> (f32, f32) {
    let mut sum_c = 0.0f32;
    let mut sum_s = 0.0f32;
    let mut fallback_c = 0.0f32;
    let mut fallback_s = 0.0f32;

    for bx in boxes.iter() {
        let w = bx.len;
        let c2 = bx.ux * bx.ux - bx.uy * bx.uy;
        let s2 = 2.0 * bx.ux * bx.uy;
        fallback_c += w * c2;
        fallback_s += w * s2;
        if bx.len / bx.thick.max(1.0) >= 2.2 {
            sum_c += w * c2;
            sum_s += w * s2;
        }
    }

    let (fc, fs) = if sum_c * sum_c + sum_s * sum_s > 1e-6 {
        (sum_c, sum_s)
    } else {
        (fallback_c, fallback_s)
    };

    let mut g_theta = 0.5 * fs.atan2(fc);
    let mut g_ux = g_theta.cos();
    let mut g_uy = g_theta.sin();

    // Canonical direction: left-to-right (or top-to-bottom if strictly vertical)
    if g_ux < -1e-3 || (g_ux.abs() <= 1e-3 && g_uy < 0.0) {
        g_ux = -g_ux;
        g_uy = -g_uy;
        g_theta = g_uy.atan2(g_ux);
    }
    let _ = g_theta;

    for bx in boxes.iter_mut() {
        if bx.ux * g_ux + bx.uy * g_uy < 0.0 {
            bx.reproject(-bx.ux, -bx.uy, px_dx, px_dy);
        }
        let dot = bx.ux * g_ux + bx.uy * g_uy;
        if bx.len / bx.thick.max(1.0) < 2.2 || dot < 0.866 {
            bx.reproject(g_ux, g_uy, px_dx, px_dy);
        }
    }

    (g_ux, g_uy)
}

/// Resolves 180° (upside-down) or 90°/270° reading direction ambiguity using top strips.
fn resolve_reading_direction(
    rec_model: &Model,
    alphabet: &[String],
    rgb: &RgbImage,
    boxes: &mut [OrientedBox],
    g_ux: &mut f32,
    g_uy: &mut f32,
) -> Result<()> {
    let mut indices: Vec<usize> = (0..boxes.len()).collect();
    indices.sort_by(|&a, &b| {
        boxes[b]
            .len
            .partial_cmp(&boxes[a].len)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    indices.truncate(5);

    let mut norm_score = 0.0f32;
    let mut norm_conf_sum = 0.0f32;
    let mut norm_cnt = 0usize;

    for &idx in &indices {
        let (txt, conf) = recognize_oriented_box(rec_model, alphabet, rgb, &boxes[idx])?;
        let char_len = txt.trim().chars().count().max(1) as f32;
        norm_score += conf * char_len;
        if !txt.trim().is_empty() {
            norm_conf_sum += conf;
            norm_cnt += 1;
        }
    }

    let norm_mean = if norm_cnt > 0 {
        norm_conf_sum / norm_cnt as f32
    } else {
        0.0
    };

    // Always test flipped direction when vertical (|uy| > cos 45°) or when normal score is weak
    if g_uy.abs() > 0.707 || norm_mean < 0.85 {
        let mut flip_score = 0.0f32;
        for &idx in &indices {
            let flipped = OrientedBox {
                cx: boxes[idx].cx,
                cy: boxes[idx].cy,
                ux: -boxes[idx].ux,
                uy: -boxes[idx].uy,
                len: boxes[idx].len,
                thick: boxes[idx].thick,
                pts: Vec::new(),
            };
            let (txt, conf) = recognize_oriented_box(rec_model, alphabet, rgb, &flipped)?;
            let char_len = txt.trim().chars().count().max(1) as f32;
            flip_score += conf * char_len;
        }

        if flip_score > norm_score * 1.05 {
            for bx in boxes.iter_mut() {
                bx.ux = -bx.ux;
                bx.uy = -bx.uy;
            }
            *g_ux = -*g_ux;
            *g_uy = -*g_uy;
        }
    }

    Ok(())
}

fn group_oriented_boxes_into_lines(
    mut boxes: Vec<OrientedBox>,
    g_ux: f32,
    g_uy: f32,
) -> Vec<Vec<OrientedBox>> {
    let g_vx = -g_uy;
    let g_vy = g_ux;

    boxes.sort_by(|a, b| {
        let va = a.cx * g_vx + a.cy * g_vy;
        let vb = b.cx * g_vx + b.cy * g_vy;
        va.partial_cmp(&vb).unwrap_or(std::cmp::Ordering::Equal)
    });

    let mut lines: Vec<Vec<OrientedBox>> = Vec::new();
    for bx in boxes {
        let vc = bx.cx * g_vx + bx.cy * g_vy;
        let mut placed = false;

        for line in &mut lines {
            let count = line.len() as f32;
            let lvc = line.iter().map(|x| x.cx * g_vx + x.cy * g_vy).sum::<f32>() / count;
            let lthick = line.iter().map(|x| x.thick).sum::<f32>() / count;
            if (vc - lvc).abs() <= bx.thick.max(lthick) * 0.5 {
                line.push(bx);
                placed = true;
                break;
            }
        }

        if !placed {
            lines.push(vec![bx]);
        }
    }

    for line in &mut lines {
        line.sort_by(|a, b| {
            let ua = a.cx * g_ux + a.cy * g_uy;
            let ub = b.cx * g_ux + b.cy * g_uy;
            ua.partial_cmp(&ub).unwrap_or(std::cmp::Ordering::Equal)
        });
    }
    lines
}

fn recognize_oriented_box(
    rec_model: &Model,
    alphabet: &[String],
    rgb: &RgbImage,
    bx: &OrientedBox,
) -> Result<(String, f32)> {
    let (w, h) = rgb.dimensions();
    if w == 0 || h == 0 || bx.len <= 0.0 || bx.thick <= 0.0 {
        return Ok((String::new(), 0.0));
    }

    let rec_h = 48usize;
    let rec_w = ((bx.len * (rec_h as f32 / bx.thick.max(1.0))).round() as usize).max(8);
    let hw = rec_h * rec_w;
    let mut rec_input = vec![0.0f32; 3 * hw];

    let raw = rgb.as_raw();
    let stride = w as usize;
    let max_x = (w as f32 - 1.001).max(0.0);
    let max_y = (h as f32 - 1.001).max(0.0);
    let max_xi = w as usize - 1;
    let max_yi = h as usize - 1;

    let vx = -bx.uy;
    let vy = bx.ux;

    for row in 0..rec_h {
        let v_off = ((row as f32 + 0.5) / rec_h as f32 - 0.5) * bx.thick;
        for col in 0..rec_w {
            let u_off = ((col as f32 + 0.5) / rec_w as f32 - 0.5) * bx.len;
            let sx = (bx.cx + u_off * bx.ux + v_off * vx).clamp(0.0, max_x);
            let sy = (bx.cy + u_off * bx.uy + v_off * vy).clamp(0.0, max_y);

            let x0 = sx.floor() as usize;
            let y0 = sy.floor() as usize;
            let x1 = (x0 + 1).min(max_xi);
            let y1 = (y0 + 1).min(max_yi);
            let fx = sx - x0 as f32;
            let fy = sy - y0 as f32;

            let w00 = (1.0 - fx) * (1.0 - fy);
            let w10 = fx * (1.0 - fy);
            let w01 = (1.0 - fx) * fy;
            let w11 = fx * fy;

            let i00 = (y0 * stride + x0) * 3;
            let i10 = (y0 * stride + x1) * 3;
            let i01 = (y1 * stride + x0) * 3;
            let i11 = (y1 * stride + x1) * 3;

            let r = raw[i00] as f32 * w00
                + raw[i10] as f32 * w10
                + raw[i01] as f32 * w01
                + raw[i11] as f32 * w11;
            let g = raw[i00 + 1] as f32 * w00
                + raw[i10 + 1] as f32 * w10
                + raw[i01 + 1] as f32 * w01
                + raw[i11 + 1] as f32 * w11;
            let b = raw[i00 + 2] as f32 * w00
                + raw[i10 + 2] as f32 * w10
                + raw[i01 + 2] as f32 * w01
                + raw[i11 + 2] as f32 * w11;

            let out_idx = row * rec_w + col;
            // BGR channel order, normalized to [-1, 1]
            rec_input[out_idx] = (b / 255.0 - 0.5) / 0.5;
            rec_input[hw + out_idx] = (g / 255.0 - 0.5) / 0.5;
            rec_input[2 * hw + out_idx] = (r / 255.0 - 0.5) / 0.5;
        }
    }

    let rec_view = ValueView::from_shape([1, 3, rec_h, rec_w], &rec_input)
        .map_err(|e| OcrError::InferenceError(format!("Invalid rec input tensor: {e}")))?;
    let rec_val = rec_model
        .run_one(rec_view.into(), None)
        .map_err(|e| OcrError::InferenceError(format!("Recognition inference failed: {e}")))?;
    let rec_tensor: Tensor<f32> = rec_val
        .into_tensor::<f32>()
        .ok_or_else(|| OcrError::InferenceError("Recognition output is not f32".to_string()))?;

    let shape = rec_tensor.shape();
    if shape.len() != 3 || shape[2] == 0 {
        return Err(OcrError::InferenceError(format!(
            "Unexpected recognition output shape: {:?}",
            shape
        )));
    }
    let steps = shape[1];
    let num_classes = shape[2];
    let probs = rec_tensor.to_vec();

    let mut decoded = String::new();
    let mut prev_idx = 0usize;
    let mut conf_sum = 0.0f32;
    let mut conf_cnt = 0usize;

    for t in 0..steps {
        let offset = t * num_classes;
        let mut best_idx = 0usize;
        let mut best_prob = f32::NEG_INFINITY;
        for c in 0..num_classes {
            let p = probs[offset + c];
            if p > best_prob {
                best_prob = p;
                best_idx = c;
            }
        }
        if best_idx != 0 && best_idx != prev_idx && best_idx < alphabet.len() {
            decoded.push_str(&alphabet[best_idx]);
            conf_sum += best_prob;
            conf_cnt += 1;
        }
        prev_idx = best_idx;
    }

    let mean_conf = if conf_cnt > 0 {
        conf_sum / conf_cnt as f32
    } else {
        0.0
    };
    Ok((decoded, mean_conf))
}

fn build_line_block(block_idx: usize, recognized_boxes: Vec<(OrientedBox, String, f32)>) -> Block {
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    let mut conf_sum = 0.0f64;
    let mut text_parts = Vec::with_capacity(recognized_boxes.len());
    let mut words = Vec::new();

    for (bx, box_text, conf) in &recognized_boxes {
        let [bx0, by0, bx1, by1] = bx.bounds();
        min_x = min_x.min(bx0);
        min_y = min_y.min(by0);
        max_x = max_x.max(bx1);
        max_y = max_y.max(by1);
        conf_sum += *conf as f64;
        text_parts.push(box_text.as_str());

        let box_w = (bx1 - bx0).max(1.0);
        let box_h = (by1 - by0).max(1.0);
        let total_chars = box_text.chars().count().max(1) as f64;
        let mut char_cursor = 0usize;

        for word_str in box_text.split_whitespace() {
            let word_chars = word_str.chars().count();
            let wx0 = bx0 + box_w * (char_cursor as f64 / total_chars);
            let wx1 = bx0 + box_w * ((char_cursor + word_chars) as f64 / total_chars);
            let w_width = (wx1 - wx0).max(1.0);

            let characters = word_str
                .chars()
                .enumerate()
                .map(|(ci, ch)| {
                    let cx0 = wx0 + w_width * (ci as f64 / word_chars.max(1) as f64);
                    let cw = (w_width / word_chars.max(1) as f64).max(1.0);
                    Character {
                        text: ch.to_string(),
                        confidence: Some(*conf),
                        bounding_box: Some(BoundingBox::new(cx0, by0, cw, box_h)),
                    }
                })
                .collect();

            words.push(Word {
                text: word_str.to_string(),
                confidence: Some(*conf),
                bounding_box: Some(BoundingBox::new(wx0, by0, w_width, box_h)),
                polygon: None,
                characters,
            });

            char_cursor += word_chars + 1;
        }
    }

    let avg_conf = (conf_sum / recognized_boxes.len().max(1) as f64) as f32;
    let line_str = text_parts.join("  ");
    let line_bbox = BoundingBox::new(min_x, min_y, (max_x - min_x).max(1.0), (max_y - min_y).max(1.0));
    let line_poly = vec![
        Point { x: min_x, y: min_y },
        Point { x: max_x, y: min_y },
        Point { x: max_x, y: max_y },
        Point { x: min_x, y: max_y },
    ];

    let line = Line {
        text: line_str.clone(),
        confidence: Some(avg_conf),
        bounding_box: Some(line_bbox.clone()),
        polygon: Some(line_poly.clone()),
        words,
    };

    Block {
        id: format!("block_{block_idx}"),
        text: line_str,
        confidence: Some(avg_conf),
        bounding_box: Some(line_bbox),
        polygon: Some(line_poly),
        lines: vec![line],
        paragraphs: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_oriented_ocr_rotations() {
        let engine = OcrEngine::new(EngineConfig::default());
        assert!(engine.has_models_loaded(), "PaddleOCR models must load in test env");

        let img_path = Path::new("../example/assets/facture_test_ocr.jpg");
        let raw = std::fs::read(img_path).expect("sample invoice should exist");
        let base = decode_image_with_exif(&raw).expect("sample invoice should decode");

        for (label, rotated) in [
            ("0deg", base.clone()),
            ("90deg", base.rotate90()),
            ("180deg", base.rotate180()),
            ("270deg", base.rotate270()),
        ] {
            let res = engine.recognize(&rotated).expect("recognize should succeed");
            assert!(
                res.text.contains("FACTURE") && res.text.contains("Digital Factory"),
                "Rotation {label} failed to extract expected text; got: {}",
                res.text
            );
        }
    }
}
