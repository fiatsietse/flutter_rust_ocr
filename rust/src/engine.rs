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

        let raw_boxes = extract_text_boxes(&prob_map[..nh * nw], nh, nw, width, height);
        if raw_boxes.is_empty() {
            return Ok(Vec::new());
        }

        let min_conf = self.config.confidence_threshold.max(0.62);
        let grouped_lines = group_boxes_into_lines(raw_boxes);
        let mut blocks = Vec::new();

        for line_boxes in grouped_lines {
            let mut recognized_boxes: Vec<([u32; 4], String, f32)> = Vec::new();
            for bx in line_boxes {
                let (txt, conf) = recognize_crop(&models.rec, &models.alphabet, &rgb, bx)?;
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

fn extract_text_boxes(
    prob_map: &[f32],
    nh: usize,
    nw: usize,
    orig_w: u32,
    orig_h: u32,
) -> Vec<[u32; 4]> {
    let mut visited = vec![false; nh * nw];
    let mut boxes = Vec::new();
    let mut queue = VecDeque::new();

    for y in 0..nh {
        for x in 0..nw {
            let start_idx = y * nw + x;
            if visited[start_idx] || prob_map[start_idx] <= 0.3 {
                continue;
            }
            visited[start_idx] = true;
            queue.push_back((y, x));

            let mut min_y = y;
            let mut max_y = y;
            let mut min_x = x;
            let mut max_x = x;
            let mut count = 0usize;

            while let Some((cy, cx)) = queue.pop_front() {
                count += 1;
                min_y = min_y.min(cy);
                max_y = max_y.max(cy);
                min_x = min_x.min(cx);
                max_x = max_x.max(cx);

                if cy > 0 {
                    let ni = (cy - 1) * nw + cx;
                    if !visited[ni] && prob_map[ni] > 0.3 {
                        visited[ni] = true;
                        queue.push_back((cy - 1, cx));
                    }
                }
                if cy + 1 < nh {
                    let ni = (cy + 1) * nw + cx;
                    if !visited[ni] && prob_map[ni] > 0.3 {
                        visited[ni] = true;
                        queue.push_back((cy + 1, cx));
                    }
                }
                if cx > 0 {
                    let ni = cy * nw + (cx - 1);
                    if !visited[ni] && prob_map[ni] > 0.3 {
                        visited[ni] = true;
                        queue.push_back((cy, cx - 1));
                    }
                }
                if cx + 1 < nw {
                    let ni = cy * nw + (cx + 1);
                    if !visited[ni] && prob_map[ni] > 0.3 {
                        visited[ni] = true;
                        queue.push_back((cy, cx + 1));
                    }
                }
            }

            if count >= 12 && (max_x - min_x) >= 3 && (max_y - min_y) >= 3 {
                let bh = (max_y - min_y + 1) as f32;
                let pad_y = (bh * 0.55).round().max(4.0);
                let pad_x = (bh * 0.65).round().max(5.0);

                let sx0 = (((min_x as f32 - pad_x) * orig_w as f32 / nw as f32).floor() as i32)
                    .max(0) as u32;
                let sy0 = (((min_y as f32 - pad_y) * orig_h as f32 / nh as f32).floor() as i32)
                    .max(0) as u32;
                let sx1 = (((max_x as f32 + 1.0 + pad_x) * orig_w as f32 / nw as f32).ceil()
                    as i32)
                    .min(orig_w as i32) as u32;
                let sy1 = (((max_y as f32 + 1.0 + pad_y) * orig_h as f32 / nh as f32).ceil()
                    as i32)
                    .min(orig_h as i32) as u32;

                if sx1 > sx0 && sy1 > sy0 {
                    boxes.push([sx0, sy0, sx1, sy1]);
                }
            }
        }
    }

    boxes
}

fn group_boxes_into_lines(mut boxes: Vec<[u32; 4]>) -> Vec<Vec<[u32; 4]>> {
    boxes.sort_by(|a, b| {
        let ya = (a[1] + a[3]) as f32 * 0.5;
        let yb = (b[1] + b[3]) as f32 * 0.5;
        ya.partial_cmp(&yb).unwrap_or(std::cmp::Ordering::Equal)
    });

    let mut lines: Vec<Vec<[u32; 4]>> = Vec::new();
    for bx in boxes {
        let yc = (bx[1] + bx[3]) as f32 * 0.5;
        let bh = (bx[3] - bx[1]) as f32;
        let mut placed = false;

        for line in &mut lines {
            let count = line.len() as f32;
            let lyc = line.iter().map(|x| (x[1] + x[3]) as f32 * 0.5).sum::<f32>() / count;
            let lbh = line.iter().map(|x| (x[3] - x[1]) as f32).sum::<f32>() / count;
            if (yc - lyc).abs() <= bh.max(lbh) * 0.5 {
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
        line.sort_by_key(|b| b[0]);
    }
    lines
}

fn recognize_crop(
    rec_model: &Model,
    alphabet: &[String],
    rgb: &RgbImage,
    bx: [u32; 4],
) -> Result<(String, f32)> {
    let cw = bx[2] - bx[0];
    let ch = bx[3] - bx[1];
    if cw == 0 || ch == 0 {
        return Ok((String::new(), 0.0));
    }

    let rec_h = 48u32;
    let rec_w = ((cw as f32 * (rec_h as f32 / ch as f32)).round() as u32).max(8);

    let crop = imageops::crop_imm(rgb, bx[0], bx[1], cw, ch).to_image();
    let resized = imageops::resize(&crop, rec_w, rec_h, imageops::FilterType::CatmullRom);

    let rh = rec_h as usize;
    let rw = rec_w as usize;
    let hw = rh * rw;
    let mut rec_input = vec![0.0f32; 3 * hw];
    let raw = resized.as_raw();

    for idx in 0..hw {
        let r = raw[idx * 3] as f32 / 255.0;
        let g = raw[idx * 3 + 1] as f32 / 255.0;
        let b = raw[idx * 3 + 2] as f32 / 255.0;
        // BGR channel order, normalized to [-1, 1]
        rec_input[idx] = (b - 0.5) / 0.5;
        rec_input[hw + idx] = (g - 0.5) / 0.5;
        rec_input[2 * hw + idx] = (r - 0.5) / 0.5;
    }

    let rec_view = ValueView::from_shape([1, 3, rh, rw], &rec_input)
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

fn build_line_block(block_idx: usize, recognized_boxes: Vec<([u32; 4], String, f32)>) -> Block {
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    let mut conf_sum = 0.0f64;
    let mut text_parts = Vec::with_capacity(recognized_boxes.len());
    let mut words = Vec::new();

    for (bx, box_text, conf) in &recognized_boxes {
        let bx0 = bx[0] as f64;
        let by0 = bx[1] as f64;
        let bx1 = bx[2] as f64;
        let by1 = bx[3] as f64;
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
