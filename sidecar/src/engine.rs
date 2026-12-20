use std::collections::HashMap;
use std::time::Instant;

use candle_core::{DType, Device};
use gliner_rs::model_path::{self, VariantDef};
use gliner_rs::{ClassificationSpec, ExtractOptions, GLiNER2, Schema};
use serde::{Deserialize, Serialize};

/// Known GLiNER2.5 model variants.
const VARIANTS: &[VariantDef] = &[
    VariantDef {
        key: "multi",
        hf_repo: "fastino/gliner2.5-multi-v1",
    },
    VariantDef {
        key: "base",
        hf_repo: "fastino/gliner2.5-base-v1",
    },
    VariantDef {
        key: "small",
        hf_repo: "fastino/gliner2.5-small-v1",
    },
];

/// Metadata about the loaded model, returned by `/health` and included in `/v1/analyze` responses.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelInfo {
    pub model: String,
    pub device: String,
    pub dtype: String,
    pub batch_size: usize,
}

/// Request body for `POST /v1/analyze`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnalyzeRequest {
    pub texts: Vec<String>,
    #[serde(default)]
    pub categories: Vec<String>,
    #[serde(default)]
    pub multi_label: bool,
    #[serde(default)]
    pub entity_types: Vec<String>,
    pub threshold: f32,
    pub classification_threshold: f32,
}

/// Response body for `POST /v1/analyze`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnalyzeResponse {
    pub model: String,
    pub device: String,
    pub duration_ms: u64,
    pub results: Vec<ItemAnalysisResult>,
}

/// Per-item analysis result containing classified categories and extracted entities.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ItemAnalysisResult {
    pub categories: Vec<ScoredCategory>,
    pub entities: Vec<ExtractedEntity>,
}

/// A category label with its confidence score.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScoredCategory {
    pub label: String,
    pub confidence: f32,
}

/// An extracted entity with its text, label, and confidence score.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtractedEntity {
    pub text: String,
    pub label: String,
    pub confidence: f32,
}

/// Trait abstracting batch text analysis, enabling mock implementations for testing.
pub trait BatchAnalyzer: Send + Sync + 'static {
    fn model_info(&self) -> ModelInfo;
    fn analyze_batch(&self, req: &AnalyzeRequest) -> anyhow::Result<Vec<ItemAnalysisResult>>;
}

/// Parse a single `gliner-rs` extract result into an [`ItemAnalysisResult`].
///
/// Handles both single-label (JSON object) and multi-label (JSON array) classification
/// shapes, filters categories below `classification_threshold`, deduplicates entities by
/// `(text.trim().to_lowercase(), label)` keeping the highest confidence, and sorts
/// descending by confidence.
pub fn parse_extract_value(
    val: &serde_json::Value,
    classification_threshold: f32,
) -> ItemAnalysisResult {
    let mut entities = Vec::new();

    // Parse entities: val["entities"] is { "<label>": [ { "text": "...", "confidence": 0.98 }, ... ] }
    if let Some(entities_obj) = val.get("entities").and_then(|v| v.as_object()) {
        for (label, items) in entities_obj {
            if let Some(arr) = items.as_array() {
                for item in arr {
                    if let (Some(text), Some(confidence)) = (
                        item.get("text").and_then(|v| v.as_str()),
                        item.get("confidence").and_then(|v| v.as_f64()),
                    ) {
                        entities.push(ExtractedEntity {
                            text: text.to_string(),
                            label: label.clone(),
                            confidence: confidence as f32,
                        });
                    }
                }
            }
        }
    }

    // Deduplicate entities by (text.trim().to_lowercase(), label), keeping highest confidence.
    let mut deduped: HashMap<(String, String), ExtractedEntity> = HashMap::new();
    for entity in entities {
        let key = (entity.text.trim().to_lowercase(), entity.label.clone());
        match deduped.get(&key) {
            Some(existing) if existing.confidence >= entity.confidence => {}
            _ => {
                deduped.insert(key, entity);
            }
        }
    }
    let mut entities: Vec<ExtractedEntity> = deduped.into_values().collect();
    entities.sort_by(|a, b| {
        b.confidence
            .partial_cmp(&a.confidence)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    // Parse categories.
    let mut categories = Vec::new();
    if let Some(cat_val) = val.get("category") {
        match cat_val {
            // Single-label: { "label": "...", "confidence": 0.94 }
            serde_json::Value::Object(_) => {
                if let (Some(label), Some(confidence)) = (
                    cat_val.get("label").and_then(|v| v.as_str()),
                    cat_val.get("confidence").and_then(|v| v.as_f64()),
                ) {
                    let confidence = confidence as f32;
                    if confidence >= classification_threshold {
                        categories.push(ScoredCategory {
                            label: label.to_string(),
                            confidence,
                        });
                    }
                }
            }
            // Multi-label: [ { "label": "...", "confidence": 0.94 }, ... ]
            serde_json::Value::Array(arr) => {
                for item in arr {
                    if let (Some(label), Some(confidence)) = (
                        item.get("label").and_then(|v| v.as_str()),
                        item.get("confidence").and_then(|v| v.as_f64()),
                    ) {
                        let confidence = confidence as f32;
                        if confidence >= classification_threshold {
                            categories.push(ScoredCategory {
                                label: label.to_string(),
                                confidence,
                            });
                        }
                    }
                }
                categories.sort_by(|a, b| {
                    b.confidence
                        .partial_cmp(&a.confidence)
                        .unwrap_or(std::cmp::Ordering::Equal)
                });
            }
            _ => {}
        }
    }

    ItemAnalysisResult {
        categories,
        entities,
    }
}

/// Create a compute device, returning a clear error when CUDA is requested but not compiled in.
fn create_device(use_cuda: bool) -> anyhow::Result<Device> {
    if !use_cuda {
        return Ok(Device::Cpu);
    }
    create_cuda_device()
}

#[cfg(feature = "cuda")]
fn create_cuda_device() -> anyhow::Result<Device> {
    Ok(Device::new_cuda(0)?)
}

#[cfg(not(feature = "cuda"))]
fn create_cuda_device() -> anyhow::Result<Device> {
    anyhow::bail!("binary built without --features cuda")
}

/// GLiNER2.5 inference engine implementing [`BatchAnalyzer`].
pub struct GlinerEngine {
    model: GLiNER2,
    info: ModelInfo,
    batch_size: usize,
    max_words: usize,
}

impl GlinerEngine {
    /// Load a GLiNER2.5 model and return a configured engine.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        explicit_path: Option<&str>,
        variant: Option<&str>,
        use_cuda: bool,
        use_fp16: bool,
        batch_size: usize,
        max_words: usize,
    ) -> anyhow::Result<Self> {
        let model_dir = model_path::resolve(
            VARIANTS,
            "multi",
            explicit_path.map(std::path::PathBuf::from),
            variant,
        )?;

        let device = create_device(use_cuda)?;
        let dtype = if use_fp16 { DType::F16 } else { DType::F32 };
        let model = GLiNER2::load(&model_dir, &device, dtype)?;

        if use_cuda {
            let warmup_start = std::time::Instant::now();
            let warmup_schema = Schema::new()
                .entities(["organization"])
                .classification(ClassificationSpec::new("category", ["general"]));
            let warmup_opts = ExtractOptions {
                threshold: 0.5,
                include_confidence: true,
                include_spans: false,
                overlap_policy: None,
                max_words: Some(max_words.min(32)),
            };
            let _ = model.extract_batch(&["warmup"], &warmup_schema, &warmup_opts);
            tracing::info!(
                warmup_ms = warmup_start.elapsed().as_millis() as u64,
                "completed CUDA warmup inference"
            );
        }

        let model_name = if let Some(path) = explicit_path {
            path.to_string()
        } else {
            let key = variant.unwrap_or("multi");
            VARIANTS
                .iter()
                .find(|v| v.key == key)
                .map(|v| v.hf_repo.to_string())
                .unwrap_or_else(|| "fastino/gliner2.5-multi-v1".to_string())
        };

        let batch_size = batch_size.max(1);
        let info = ModelInfo {
            model: model_name,
            device: if use_cuda {
                "cuda:0".to_string()
            } else {
                "cpu".to_string()
            },
            dtype: if use_fp16 {
                "f16".to_string()
            } else {
                "f32".to_string()
            },
            batch_size,
        };

        Ok(Self {
            model,
            info,
            batch_size,
            max_words,
        })
    }
}

impl BatchAnalyzer for GlinerEngine {
    fn model_info(&self) -> ModelInfo {
        self.info.clone()
    }

    fn analyze_batch(&self, req: &AnalyzeRequest) -> anyhow::Result<Vec<ItemAnalysisResult>> {
        let start = Instant::now();
        let mut schema = Schema::new();
        if !req.entity_types.is_empty() {
            schema = schema.entities(req.entity_types.iter().map(String::as_str));
        }
        if !req.categories.is_empty() {
            let mut cls =
                ClassificationSpec::new("category", req.categories.iter().map(String::as_str));
            if req.multi_label {
                cls = cls.multi_label(req.classification_threshold);
            }
            schema = schema.classification(cls);
        }

        let opts = ExtractOptions {
            threshold: req.threshold,
            include_confidence: true,
            include_spans: false,
            overlap_policy: None,
            max_words: Some(self.max_words),
        };

        let mut results = Vec::with_capacity(req.texts.len());
        for (chunk_index, chunk) in req.texts.chunks(self.batch_size).enumerate() {
            let refs: Vec<&str> = chunk.iter().map(String::as_str).collect();
            let chunk_start = Instant::now();
            let raw_values = match self.model.extract_batch(&refs, &schema, &opts) {
                Ok(values) => values,
                Err(err) => {
                    tracing::warn!(
                        text_count = req.texts.len(),
                        duration_ms = start.elapsed().as_millis() as u64,
                        "analyze batch failed"
                    );
                    return Err(err);
                }
            };
            tracing::debug!(
                chunk_index,
                chunk_size = chunk.len(),
                duration_ms = chunk_start.elapsed().as_millis() as u64,
                "analyze chunk completed"
            );
            for val in &raw_values {
                results.push(parse_extract_value(val, req.classification_threshold));
            }
        }
        tracing::debug!(
            text_count = req.texts.len(),
            result_count = results.len(),
            batch_size = self.batch_size,
            duration_ms = start.elapsed().as_millis() as u64,
            "analyze batch completed"
        );

        Ok(results)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_extract_value_single_label_above_threshold() {
        let val = serde_json::json!({
            "entities": {},
            "category": { "label": "AI", "confidence": 0.9 }
        });
        let result = parse_extract_value(&val, 0.5);
        assert_eq!(result.categories.len(), 1);
        assert_eq!(result.categories[0].label, "AI");
        assert_eq!(result.categories[0].confidence, 0.9);
    }

    #[test]
    fn parse_extract_value_single_label_below_threshold() {
        let val = serde_json::json!({
            "entities": {},
            "category": { "label": "AI", "confidence": 0.3 }
        });
        let result = parse_extract_value(&val, 0.5);
        assert!(result.categories.is_empty());
    }

    #[test]
    fn parse_extract_value_multi_label_filters_below_threshold() {
        let val = serde_json::json!({
            "entities": {},
            "category": [
                { "label": "AI", "confidence": 0.9 },
                { "label": "Security", "confidence": 0.2 }
            ]
        });
        let result = parse_extract_value(&val, 0.5);
        assert_eq!(result.categories.len(), 1);
        assert_eq!(result.categories[0].label, "AI");
        assert_eq!(result.categories[0].confidence, 0.9);
    }

    #[test]
    fn parse_extract_value_multi_label_sorted_descending() {
        let val = serde_json::json!({
            "entities": {},
            "category": [
                { "label": "Security", "confidence": 0.6 },
                { "label": "AI", "confidence": 0.9 },
                { "label": "Programming", "confidence": 0.7 }
            ]
        });
        let result = parse_extract_value(&val, 0.5);
        assert_eq!(result.categories.len(), 3);
        assert_eq!(result.categories[0].label, "AI");
        assert_eq!(result.categories[1].label, "Programming");
        assert_eq!(result.categories[2].label, "Security");
    }

    #[test]
    fn parse_extract_value_entity_dedup() {
        let val = serde_json::json!({
            "entities": {
                "organization": [
                    { "text": "NVIDIA", "confidence": 0.9 },
                    { "text": "nvidia", "confidence": 0.8 }
                ]
            },
            "category": null
        });
        let result = parse_extract_value(&val, 0.5);
        assert_eq!(result.entities.len(), 1);
        assert_eq!(result.entities[0].text, "NVIDIA");
        assert_eq!(result.entities[0].confidence, 0.9);
    }

    #[test]
    fn parse_extract_value_entity_dedup_different_labels() {
        let val = serde_json::json!({
            "entities": {
                "organization": [
                    { "text": "Apple", "confidence": 0.9 }
                ],
                "product": [
                    { "text": "Apple", "confidence": 0.8 }
                ]
            },
            "category": null
        });
        let result = parse_extract_value(&val, 0.5);
        // Same text but different labels — both kept.
        assert_eq!(result.entities.len(), 2);
    }

    #[test]
    fn parse_extract_value_entities_sorted_descending() {
        let val = serde_json::json!({
            "entities": {
                "organization": [
                    { "text": "Small Co", "confidence": 0.5 },
                    { "text": "Big Corp", "confidence": 0.95 }
                ]
            },
            "category": null
        });
        let result = parse_extract_value(&val, 0.5);
        assert_eq!(result.entities.len(), 2);
        assert_eq!(result.entities[0].text, "Big Corp");
        assert_eq!(result.entities[1].text, "Small Co");
    }

    #[test]
    fn parse_extract_value_no_category_field() {
        let val = serde_json::json!({
            "entities": {}
        });
        let result = parse_extract_value(&val, 0.5);
        assert!(result.categories.is_empty());
        assert!(result.entities.is_empty());
    }

    #[test]
    fn parse_extract_value_category_null() {
        let val = serde_json::json!({
            "entities": {},
            "category": null
        });
        let result = parse_extract_value(&val, 0.5);
        assert!(result.categories.is_empty());
    }

    #[test]
    fn parse_extract_value_multi_label_all_below_threshold() {
        let val = serde_json::json!({
            "entities": {},
            "category": [
                { "label": "AI", "confidence": 0.1 },
                { "label": "Security", "confidence": 0.2 }
            ]
        });
        let result = parse_extract_value(&val, 0.5);
        assert!(result.categories.is_empty());
    }
}
