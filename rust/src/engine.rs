use std::path::{Path, PathBuf};
use std::time::Instant;
use image::{DynamicImage, GenericImageView};
use ocrs::{ImageSource, OcrEngine as OcrsCoreEngine, OcrEngineParams, TextItem};
use rten::Model;

use crate::errors::{OcrError, Result};
use crate::models::{Block, BoundingBox, Character, Line, OcrResult, Page, Point, Word};
use crate::preprocessing::PreprocessingMode;
use crate::quality::{QualityAnalyzer, QualityReport};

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
    ocrs: Option<OcrsCoreEngine>,
}

impl OcrEngine {
    /// Creates an engine and attempts to locate default ONNX models on disk.
    pub fn new(config: EngineConfig) -> Self {
        let ocrs = Self::try_load_from_disk(&config).ok();
        Self { config, ocrs }
    }

    /// Creates an engine using in-memory ONNX detection and recognition models.
    pub fn from_model_bytes(
        config: EngineConfig,
        detection_bytes: Vec<u8>,
        recognition_bytes: Vec<u8>,
    ) -> Result<Self> {
        let det_model = Model::load(detection_bytes)
            .map_err(|e| OcrError::InferenceError(format!("Failed to load detection model: {e}")))?;
        let rec_model = Model::load(recognition_bytes)
            .map_err(|e| OcrError::InferenceError(format!("Failed to load recognition model: {e}")))?;

        let ocrs = Self::build_ocrs(det_model, rec_model)?;
        Ok(Self {
            config,
            ocrs: Some(ocrs),
        })
    }

    /// Creates an engine using ONNX detection and recognition model files on disk.
    pub fn from_model_files(
        config: EngineConfig,
        det_path: &Path,
        rec_path: &Path,
    ) -> Result<Self> {
        let det_model = Model::load_file(det_path).map_err(|e| {
            OcrError::ModelNotFound(format!("{} ({})", det_path.display(), e))
        })?;
        let rec_model = Model::load_file(rec_path).map_err(|e| {
            OcrError::ModelNotFound(format!("{} ({})", rec_path.display(), e))
        })?;

        let ocrs = Self::build_ocrs(det_model, rec_model)?;
        Ok(Self {
            config,
            ocrs: Some(ocrs),
        })
    }

    pub fn has_models_loaded(&self) -> bool {
        self.ocrs.is_some()
    }

    fn build_ocrs(det_model: Model, rec_model: Model) -> Result<OcrsCoreEngine> {
        let params = OcrEngineParams {
            detection_model: Some(det_model),
            recognition_model: Some(rec_model),
            ..Default::default()
        };
        OcrsCoreEngine::new(params)
            .map_err(|e| OcrError::InferenceError(format!("Failed to create ocrs engine: {e}")))
    }

    fn try_load_from_disk(config: &EngineConfig) -> Result<OcrsCoreEngine> {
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
                let det_model = Model::load_file(&det_path).map_err(|e| {
                    OcrError::InferenceError(format!("Failed to load {}: {e}", det_path.display()))
                })?;
                let rec_model = Model::load_file(&rec_path).map_err(|e| {
                    OcrError::InferenceError(format!("Failed to load {}: {e}", rec_path.display()))
                })?;
                return Self::build_ocrs(det_model, rec_model);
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
        let ocrs = self.ocrs.as_ref().ok_or_else(|| {
            OcrError::ModelNotFound(
                "Modèles OCR non chargés (text-detection.onnx / text-recognition.onnx)".to_string(),
            )
        })?;

        let (width, height) = img.dimensions();
        if width == 0 || height == 0 {
            return Ok(Vec::new());
        }

        let _threshold = self.config.confidence_threshold;
        let rgb = img.to_rgb8();
        let img_source = ImageSource::from_bytes(rgb.as_raw(), (width, height))
            .map_err(|e| OcrError::ImageError(format!("Invalid image source: {e}")))?;

        let ocr_input = ocrs
            .prepare_input(img_source)
            .map_err(|e| OcrError::InferenceError(format!("prepare_input failed: {e}")))?;

        let word_rects = ocrs
            .detect_words(&ocr_input)
            .map_err(|e| OcrError::InferenceError(format!("detect_words failed: {e}")))?;

        if word_rects.is_empty() {
            return Ok(Vec::new());
        }

        let line_rects = ocrs.find_text_lines(&ocr_input, &word_rects);
        let line_texts = ocrs
            .recognize_text(&ocr_input, &line_rects)
            .map_err(|e| OcrError::InferenceError(format!("recognize_text failed: {e}")))?;

        let mut blocks = Vec::new();
        for (i, text_line) in line_texts.into_iter().flatten().enumerate() {
            let line_str = text_line.to_string();
            if line_str.trim().is_empty() {
                continue;
            }

            let l_rect = text_line.bounding_rect();
            let line_bbox = BoundingBox::new(
                l_rect.left() as f64,
                l_rect.top() as f64,
                l_rect.width() as f64,
                l_rect.height() as f64,
            );
            let line_poly = vec![
                Point { x: l_rect.left() as f64, y: l_rect.top() as f64 },
                Point { x: l_rect.right() as f64, y: l_rect.top() as f64 },
                Point { x: l_rect.right() as f64, y: l_rect.bottom() as f64 },
                Point { x: l_rect.left() as f64, y: l_rect.bottom() as f64 },
            ];

            let words: Vec<Word> = text_line
                .words()
                .map(|w| {
                    let w_rect = w.bounding_rect();
                    let w_bbox = BoundingBox::new(
                        w_rect.left() as f64,
                        w_rect.top() as f64,
                        w_rect.width() as f64,
                        w_rect.height() as f64,
                    );
                    let characters: Vec<Character> = w
                        .chars()
                        .iter()
                        .map(|c| Character {
                            text: c.char.to_string(),
                            confidence: Some(0.95),
                            bounding_box: Some(BoundingBox::new(
                                c.rect.left() as f64,
                                c.rect.top() as f64,
                                c.rect.width() as f64,
                                c.rect.height() as f64,
                            )),
                        })
                        .collect();

                    Word {
                        text: w.to_string(),
                        confidence: Some(0.95),
                        bounding_box: Some(w_bbox),
                        polygon: None,
                        characters,
                    }
                })
                .collect();

            let line = Line {
                text: line_str.clone(),
                confidence: Some(0.95),
                bounding_box: Some(line_bbox.clone()),
                polygon: Some(line_poly.clone()),
                words,
            };

            blocks.push(Block {
                id: format!("block_{}", i + 1),
                text: line_str,
                confidence: Some(0.95),
                bounding_box: Some(line_bbox),
                polygon: Some(line_poly),
                lines: vec![line],
                paragraphs: Vec::new(),
            });
        }

        Ok(blocks)
    }
}
