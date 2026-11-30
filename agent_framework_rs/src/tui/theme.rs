//! Farbpalette, Themes und Design-Tokens im Stil der Google Antigravity CLI (`agy`).
//!
//! Standardmäßig läuft das TUI im TrueColor-Theme „Antigravity" (kühles Eisblau,
//! Cyan, sanftes Violett auf dunklen Schieferflächen). Wer ein 16-Farben-Terminal
//! nutzt, schaltet per `/theme ansi` um.

use ratatui::style::{Color, Modifier, Style};

/// Verfügbare Farbschemata (umschaltbar per `/theme`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThemeKind {
    #[default]
    Antigravity,
    TokyoNight,
    Ansi,
}

impl ThemeKind {
    /// Kurzer Bezeichner für `/theme` und Statusanzeige.
    pub fn name(self) -> &'static str {
        match self {
            ThemeKind::Antigravity => "antigravity",
            ThemeKind::TokyoNight => "tokyo-night",
            ThemeKind::Ansi => "ansi",
        }
    }

    /// Parst einen Theme-Namen (Groß-/Kleinschreibung egal).
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "antigravity" | "agy" | "default" => Some(ThemeKind::Antigravity),
            "tokyo-night" | "tokyo" | "tokyonight" => Some(ThemeKind::TokyoNight),
            "ansi" | "16" | "classic" => Some(ThemeKind::Ansi),
            _ => None,
        }
    }

    /// Alle verfügbaren Themes in Anzeige-Reihenfolge.
    pub const ALL: &'static [ThemeKind] = &[
        ThemeKind::Antigravity,
        ThemeKind::TokyoNight,
        ThemeKind::Ansi,
    ];

    /// Baut die zugehörige Farbpalette.
    pub fn palette(self) -> Theme {
        match self {
            ThemeKind::Antigravity => Theme::antigravity(),
            ThemeKind::TokyoNight => Theme::tokyo_night(),
            ThemeKind::Ansi => Theme::ansi(),
        }
    }
}

/// Semantische Farbtokens für alle UI-Zonen des TUI.
#[derive(Debug, Clone, Copy)]
pub struct Theme {
    pub kind: ThemeKind,
    /// Hauptakzent (Antigravity-Eisblau: Sparkle, User-Balken, aktiver Rahmen).
    pub accent: Color,
    /// Sekundärakzent (Cyan: Slash-Befehle, Inline-Code, Pfade).
    pub cyan: Color,
    /// Plan-/Struktur-Akzent (Violett: Plan-Modus, Überschriften, MCP).
    pub violet: Color,
    /// Erfolg (Smaragdgrün: erledigte Tools, +Diff-Zeilen, bereit).
    pub success: Color,
    /// Warnung / Aktivität (Warmes Bernstein: Spinner, Freigabe, Auto-Modus).
    pub warning: Color,
    /// Fehler (Korallrot: Fehler, -Diff-Zeilen, Abbruch).
    pub error: Color,
    /// Haupttext (klares Hellgrau-Weiß).
    pub text: Color,
    /// Nebentext (kühles Silber für Beschreibungen und Ergebnisse).
    pub text_dim: Color,
    /// Gedämpfter Text (Schiefergrau für Platzhalter, Hinweise, Metadaten).
    pub muted: Color,
    /// Dezente Trennlinien und inaktive Rahmen.
    pub border: Color,
    /// Aktiver Eingaberahmen.
    pub border_active: Color,
    /// Hintergrund für Nutzer-Nachrichten im Verlauf (subtil abgesetzt).
    pub surface_user: Color,
    /// Hintergrund für Code-Blöcke und Befehls-Vorschau.
    pub surface_code: Color,
    /// Hintergrund für schwebende Overlays und Popups.
    pub surface_popup: Color,
    /// Hintergrund für die aktuell ausgewählte Zeile in Menüs/Popups.
    pub surface_select: Color,
    /// Hintergrund für die schlanke Kopfzeile.
    pub surface_header: Color,
    /// Logo-Verlauf (links nach rechts: Eisblau → Cyan → Indigo → Violett).
    pub gradient: [Color; 5],
}

impl Default for Theme {
    fn default() -> Self {
        Self::antigravity()
    }
}

impl Theme {
    /// Signatur-Palette im Look der Google Antigravity CLI (`agy`).
    pub fn antigravity() -> Self {
        Self {
            kind: ThemeKind::Antigravity,
            accent: Color::Rgb(138, 180, 248),
            cyan: Color::Rgb(56, 189, 248),
            violet: Color::Rgb(167, 139, 250),
            success: Color::Rgb(74, 222, 128),
            warning: Color::Rgb(251, 191, 36),
            error: Color::Rgb(248, 113, 113),
            text: Color::Rgb(236, 240, 248),
            text_dim: Color::Rgb(168, 179, 196),
            muted: Color::Rgb(108, 120, 140),
            border: Color::Rgb(56, 65, 82),
            border_active: Color::Rgb(100, 149, 237),
            surface_user: Color::Rgb(28, 34, 46),
            surface_code: Color::Rgb(22, 27, 36),
            surface_popup: Color::Rgb(24, 29, 39),
            surface_select: Color::Rgb(38, 52, 76),
            surface_header: Color::Rgb(20, 24, 33),
            gradient: [
                Color::Rgb(96, 165, 250),
                Color::Rgb(56, 189, 248),
                Color::Rgb(129, 140, 248),
                Color::Rgb(167, 139, 250),
                Color::Rgb(192, 132, 252),
            ],
        }
    }

    /// Alternativ-Theme „Tokyo Night" (tiefes Indigo & Türkis).
    pub fn tokyo_night() -> Self {
        Self {
            kind: ThemeKind::TokyoNight,
            accent: Color::Rgb(122, 162, 247),
            cyan: Color::Rgb(125, 207, 255),
            violet: Color::Rgb(187, 154, 247),
            success: Color::Rgb(158, 206, 106),
            warning: Color::Rgb(224, 175, 104),
            error: Color::Rgb(247, 118, 142),
            text: Color::Rgb(192, 202, 245),
            text_dim: Color::Rgb(169, 177, 214),
            muted: Color::Rgb(86, 95, 137),
            border: Color::Rgb(65, 72, 104),
            border_active: Color::Rgb(122, 162, 247),
            surface_user: Color::Rgb(31, 35, 53),
            surface_code: Color::Rgb(22, 22, 30),
            surface_popup: Color::Rgb(26, 27, 38),
            surface_select: Color::Rgb(41, 46, 66),
            surface_header: Color::Rgb(22, 22, 30),
            gradient: [
                Color::Rgb(122, 162, 247),
                Color::Rgb(125, 207, 255),
                Color::Rgb(115, 218, 202),
                Color::Rgb(187, 154, 247),
                Color::Rgb(255, 158, 100),
            ],
        }
    }

    /// 16-Farben-Fallback für Terminals ohne TrueColor-Unterstützung.
    pub fn ansi() -> Self {
        Self {
            kind: ThemeKind::Ansi,
            accent: Color::Cyan,
            cyan: Color::LightCyan,
            violet: Color::Magenta,
            success: Color::Green,
            warning: Color::Yellow,
            error: Color::Red,
            text: Color::White,
            text_dim: Color::Gray,
            muted: Color::DarkGray,
            border: Color::DarkGray,
            border_active: Color::Cyan,
            surface_user: Color::Reset,
            surface_code: Color::Reset,
            surface_popup: Color::Black,
            surface_select: Color::DarkGray,
            surface_header: Color::Reset,
            gradient: [
                Color::Blue,
                Color::Cyan,
                Color::LightCyan,
                Color::Magenta,
                Color::LightMagenta,
            ],
        }
    }

    /// Farbe für eine Spalte im Logo-Verlauf (0..total).
    pub fn gradient_at(&self, col: usize, total: usize) -> Color {
        let n = self.gradient.len();
        if total <= 1 || n == 0 {
            return self.accent;
        }
        let idx = (col * (n - 1)) / (total - 1);
        self.gradient[idx.min(n - 1)]
    }

    /// Dezente Tasten-Hervorhebung in der Fußzeile und Hilfe.
    pub fn key_badge(&self) -> Style {
        Style::default().fg(self.text).add_modifier(Modifier::BOLD)
    }
}

/// Einfacher Vordergrund-Stil.
pub fn fg(color: Color) -> Style {
    Style::default().fg(color)
}

/// Fetter Vordergrund-Stil.
pub fn bold(color: Color) -> Style {
    fg(color).add_modifier(Modifier::BOLD)
}

/// Bilder des Warte-Spinners (Braille-Punkte, 10 Phasen für flüssigen Lauf).
pub const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// Rotierende Kurz-Tipps unter dem laufenden Spinner (abschaltbar via `/tips`,
/// analog zu `showTips` in der Antigravity CLI).
pub const USAGE_TIPS: &[&str] = &[
    "Shift+Tab wechselt den Modus: Nachfragen → Auto → Plan.",
    "Ctrl+O blendet volle Tool-Argumente und Ausgaben rückwirkend ein oder aus.",
    "Tippe / für Befehle mit Autovervollständigung oder @ zum Anhängen von Dateien.",
    "Beginne eine Eingabe mit ! für einen direkten Shell-Befehl ohne LLM-Aufruf.",
    "Ctrl+R oder /diff öffnet die farbige Git-Diff-Ansicht des Arbeitsbereichs.",
    "Shift+Enter, Ctrl+J oder ein abschließendes \\ fügt eine neue Zeile ein.",
    "Ctrl+G öffnet deine aktuelle Eingabe im externen $EDITOR.",
    "Drücke ? bei leerer Eingabe für die vollständige Tastenkürzel-Übersicht.",
    "Während der Agent arbeitet kannst du schon den nächsten Auftrag vormerken (Enter).",
    "F2 oder /mcp öffnet die interaktive Steuerung für MCP-Server und einzelne Tools.",
];

/// Kontext-Belegungsfarben passend zur Antigravity-Palette.
pub fn ctx_palette(theme: &Theme) -> [Color; 8] {
    match theme.kind {
        ThemeKind::Ansi => [
            Color::Cyan,
            Color::Magenta,
            Color::Yellow,
            Color::Green,
            Color::Blue,
            Color::LightRed,
            Color::LightCyan,
            Color::LightMagenta,
        ],
        _ => [
            theme.accent,
            theme.violet,
            theme.warning,
            theme.success,
            theme.cyan,
            theme.error,
            Color::Rgb(45, 212, 191),
            Color::Rgb(244, 114, 182),
        ],
    }
}
