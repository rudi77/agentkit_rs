//! Abstraktion für das ctxman-eigene Compaction-LLM-Backend (Spec §8). Ruft NIEMALS das LLM
//! des Agents auf (Non-Goal N1) — es ist ein separates, günstiges Modell, das ausschließlich
//! für Summarization und Fact-Extraction eingesetzt wird.

use crate::domain::Segment;
use crate::error::CtxmanError;

/// Prompt-Template der Compaction-Summarization (Spec §3.3 Schritt 2; Policy-Default).
pub const DEFAULT_TEMPLATE_ID: &str = "default-v1";
/// Prompt-Template der Promotion-Fact-Extraction (Spec §3.3 Schritt 1).
pub const FACT_EXTRACTION_TEMPLATE_ID: &str = "fact-extraction-v1";

/// A segment in the compaction window (spec §3.3). Externalized segments
/// contribute their summary because the full content lives in the blob store.
#[derive(Debug, Clone, PartialEq)]
pub struct WindowItem {
    pub content: String,
    pub kind: Option<String>,
    /// Logical origin of the segment, e.g. the tool name for a tool call.
    pub source: Option<String>,
}

impl WindowItem {
    pub fn from_segment(segment: &Segment) -> Self {
        Self {
            content: segment
                .content()
                .or(segment.summary())
                .unwrap_or_default()
                .to_string(),
            kind: Some(segment.kind().to_string()),
            source: segment.source().map(str::to_string),
        }
    }

    /// Include the tool name so the model can distinguish calls with identical arguments.
    pub fn label(&self) -> Option<String> {
        match (&self.kind, &self.source) {
            (Some(kind), Some(source)) => Some(format!("[{kind}: {source}]")),
            (Some(kind), None) => Some(format!("[{kind}]")),
            (None, Some(source)) => Some(format!("[{source}]")),
            (None, None) => None,
        }
    }
}

/// Eingabe für [`CompactionModel::summarize`]. Trägt das Segment-Fenster zusammen mit der
/// Prompt-Template-ID und dem Modell-Bezeichner aus der Policy. Provider-agnostisch und
/// I/O-frei. Wird sowohl für Compaction-Summarization als auch für Promotion-Fact-Extraction
/// verwendet (unterschiedliche `prompt_template_id`, Spec §8).
#[derive(Debug, Clone, PartialEq)]
pub struct CompactionRequest {
    pub window: Vec<WindowItem>,
    pub prompt_template_id: String,
    pub model: String,
}

/// Ergebnis eines [`CompactionModel::summarize`]-Aufrufs. `run_major_gc` nutzt `summary` als
/// Content des neu angelegten `compaction_summary`-Segments (Spec §3.3); ein leeres Summary
/// bei der Fact-Extraction bedeutet „keine dauerhaften Fakten im Fenster".
#[derive(Debug, Clone, PartialEq)]
pub struct CompactionResult {
    pub summary: String,
}

/// Synchroner Port von `ICompactionModel`. Der Host implementiert das Trait — z. B. später in
/// agentkit über dessen `Llm`-Trait; die Signatur trägt bewusst nur eigene Structs/Strings.
pub trait CompactionModel: Send + Sync {
    /// Fasst das übergebene Segment-Fenster gemäß dem angegebenen Prompt-Template zusammen
    /// oder extrahiert Fakten daraus (je nach `prompt_template_id`).
    fn summarize(&self, request: &CompactionRequest) -> Result<CompactionResult, CtxmanError>;
}
