//! Selbst-Update der installierten Executable (`agentkit --upgrade [VERSION]`).
//!
//! The domain (asset choice, version comparison, URL building, `SHA256SUMS`
//! parsing, orchestration) is ALWAYS compiled — only `std` + `serde_json`, no
//! feature gate — so it stays testable offline and without the `upgrade`
//! feature. Only the real HTTP adapter ([`UreqNetz`]) and the SHA-256
//! computation ([`sha256_hex`], crate `sha2`) depend on the `upgrade` feature.
//!
//! Trust anchors: TLS, the domains `github.com`/`api.github.com`, and the
//! release's `SHA256SUMS`. [`download_url`] and [`latest_api_url`] build the
//! URL from [`REPO`]/tag/asset themselves; the `browser_download_url` from the
//! release JSON is deliberately NEVER used, otherwise a tampered API response
//! could redirect the download. The download is checked against `SHA256SUMS`
//! before it is written, run or installed ([`expected_checksum`]); the
//! check is strict: no file, no entry, a malformed entry or a mismatch abort
//! the upgrade. The file lives in the same release as the binary, so it guards
//! against a corrupted or tampered download, not against a compromised release.

use std::path::{Path, PathBuf};

/// Das GitHub-Repository, aus dem Releases geladen werden.
pub const REPO: &str = "rudi77/agentkit_rs";

/// Shared hint for the error branch of [`asset_name`]: build from source with
/// the feature set of the full release variant.
const QUELLCODE_HINWEIS: &str = "Install from source instead: `cargo install \
     --path agentkit_app --bin agentkit --features \"tui pdf ctxman tiktoken graph work viz sandbox\"`.";

/// The platforms with release assets, for the error message of [`asset_name`].
const PLATFORMS: &str = "linux/x86_64, linux/aarch64, windows/x86_64, macos/x86_64, macos/aarch64";

/// The platforms with a static musl release asset, for the error message of
/// [`asset_name_for_libc`].
const MUSL_PLATFORMS: &str = "linux/x86_64";

/// Picks the unversioned release asset name for platform and variant.
///
/// `os`/`arch` expect the strings from `std::env::consts::OS`/`ARCH`
/// (`"linux"`/`"windows"`/`"macos"`, `"x86_64"`/`"aarch64"`). The names match
/// the `asset` entries of the build matrix in `.github/workflows/release.yml`:
/// `agentkit-<os>-<arch>` for the full variant and `agentkit-cli-<os>-<arch>`
/// for the variant without TUI, with `.exe` on Windows. Every other
/// combination (e.g. Windows on aarch64) has no asset and is a hard error
/// with a hint to build from source.
///
/// This is the choice for a build against the platform's default C library
/// (glibc on Linux); a static musl build uses [`asset_name_for_libc`].
pub fn asset_name(os: &str, arch: &str, mit_tui: bool) -> Result<&'static str, String> {
    asset_name_for_libc(os, arch, false, mit_tui)
}

/// Like [`asset_name`], but for a build against the C library `musl` names:
/// `false` = the platform default (glibc on Linux), `true` = a static musl
/// build (`cfg!(target_env = "musl")`).
///
/// A musl build upgrades to the static musl asset of the same variant,
/// `agentkit[-cli]-linux-x86_64-musl`, never to the glibc asset: on a system
/// without glibc (e.g. Alpine) that one would not start. Only Linux x86_64 has
/// a musl asset; every other musl platform is a hard error with a hint to
/// build from source.
pub fn asset_name_for_libc(
    os: &str,
    arch: &str,
    musl: bool,
    mit_tui: bool,
) -> Result<&'static str, String> {
    match (os, arch, musl, mit_tui) {
        ("linux", "x86_64", false, true) => Ok("agentkit-linux-x86_64"),
        ("linux", "x86_64", false, false) => Ok("agentkit-cli-linux-x86_64"),
        ("linux", "aarch64", false, true) => Ok("agentkit-linux-aarch64"),
        ("linux", "aarch64", false, false) => Ok("agentkit-cli-linux-aarch64"),
        ("windows", "x86_64", false, true) => Ok("agentkit-windows-x86_64.exe"),
        ("windows", "x86_64", false, false) => Ok("agentkit-cli-windows-x86_64.exe"),
        ("macos", "x86_64", false, true) => Ok("agentkit-macos-x86_64"),
        ("macos", "x86_64", false, false) => Ok("agentkit-cli-macos-x86_64"),
        ("macos", "aarch64", false, true) => Ok("agentkit-macos-aarch64"),
        ("macos", "aarch64", false, false) => Ok("agentkit-cli-macos-aarch64"),
        ("linux", "x86_64", true, true) => Ok("agentkit-linux-x86_64-musl"),
        ("linux", "x86_64", true, false) => Ok("agentkit-cli-linux-x86_64-musl"),
        (_, _, true, _) => Err(format!(
            "No static musl release asset for platform \"{os}/{arch}\" (musl assets exist \
             for {MUSL_PLATFORMS}). {QUELLCODE_HINWEIS}"
        )),
        _ => Err(format!(
            "No release asset for platform \"{os}/{arch}\" (assets exist for {PLATFORMS}). \
             {QUELLCODE_HINWEIS}"
        )),
    }
}

/// Normalisiert eine Versionsangabe (`1.2.3`/`v1.2.3`, optional `-suffix`) zu
/// einem Release-Tag (`v1.2.3`).
///
/// Bewusst restriktiv: erlaubt sind nur `<zahl>.<zahl>.<zahl>` plus ein
/// optionaler `-suffix` aus alphanumerischen Zeichen, `.` und `-`. Das
/// verhindert strukturell, dass Zeichen wie `/`, `..`, Leerraum, `?` oder `#`
/// in eine spätere URL gelangen (siehe [`download_url`]) — es braucht keine
/// gesonderte URL-Escaping-Logik, weil kein ungültiges Zeichen je bis dorthin
/// kommt.
pub fn normalisiere_tag(eingabe: &str) -> Result<String, String> {
    let fehler = || {
        format!(
            "Ungültige Versionsangabe „{eingabe}“ — erwartet wird <major>.<minor>.<patch> \
             mit optionalem -suffix, z. B. 1.2.3 oder v1.2.3-beta.1"
        )
    };
    let ohne_v = eingabe.strip_prefix('v').unwrap_or(eingabe);
    let mut teile = ohne_v.splitn(2, '-');
    let kern = teile.next().unwrap_or("");
    let suffix = teile.next();

    let zahlen: Vec<&str> = kern.split('.').collect();
    let zahlen_ok = zahlen.len() == 3
        && zahlen
            .iter()
            .all(|z| !z.is_empty() && z.chars().all(|c| c.is_ascii_digit()));
    let suffix_ok = suffix.is_none_or(|s| {
        !s.is_empty()
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
    });

    if !zahlen_ok || !suffix_ok {
        return Err(fehler());
    }
    Ok(format!("v{ohne_v}"))
}

/// Liest `tag_name` aus dem JSON-Body der GitHub-Releases-API. `None` bei
/// kaputtem JSON, fehlendem Feld oder falschem Typ.
pub fn tag_aus_release_json(body: &str) -> Option<String> {
    let wert: serde_json::Value = serde_json::from_str(body).ok()?;
    wert.get("tag_name")?.as_str().map(str::to_string)
}

/// Das führende `v` eines Release-Tags weg — `"v1.2.3"` -> `"1.2.3"`.
pub fn version_von_tag(tag: &str) -> &str {
    tag.strip_prefix('v').unwrap_or(tag)
}

/// Numerischer Vergleich dreier Versionskomponenten (`major.minor.patch`).
/// Nicht parsebare Eingaben liefern `false` statt zu paniken — ein Vergleich
/// ist hier nie ein harter Fehler.
///
/// Numerisch, nicht lexikographisch: `"0.10.0"` ist neuer als `"0.9.0"`,
/// obwohl `"0.10.0" < "0.9.0"` als String gälte.
///
/// Bei gleichem Kern ist die Version OHNE `-suffix` neuer (wie bei SemVer):
/// sonst käme, wer einen Release Candidate `0.33.0-rc.1` installiert hat, per
/// blankem `agentkit --upgrade` nie auf den finalen `0.33.0`. Zwei Suffixe
/// untereinander werden nicht verglichen (`false`) — `latest` ist bei GitHub
/// nie ein Pre-Release, der Fall tritt beim blanken Upgrade also nicht auf.
pub fn ist_neuer(a: &str, b: &str) -> bool {
    fn komponenten(s: &str) -> Option<(u64, u64, u64, bool)> {
        let ohne_v = s.strip_prefix('v').unwrap_or(s);
        let mut kern_und_suffix = ohne_v.splitn(2, '-');
        let kern = kern_und_suffix.next().unwrap_or(ohne_v);
        let hat_suffix = kern_und_suffix.next().is_some();
        let mut teile = kern.split('.');
        let x = teile.next()?.parse().ok()?;
        let y = teile.next()?.parse().ok()?;
        let z = teile.next()?.parse().ok()?;
        if teile.next().is_some() {
            return None;
        }
        Some((x, y, z, hat_suffix))
    }
    match (komponenten(a), komponenten(b)) {
        (Some((ax, ay, az, a_suffix)), Some((bx, by, bz, b_suffix))) => {
            let (kern_a, kern_b) = ((ax, ay, az), (bx, by, bz));
            kern_a > kern_b || (kern_a == kern_b && !a_suffix && b_suffix)
        }
        _ => false,
    }
}

/// Baut die Download-URL eines Assets aus `REPO`/Tag/Asset-Namen selbst —
/// niemals aus der `browser_download_url` des Release-JSON (siehe Modul-Doku).
pub fn download_url(repo: &str, tag: &str, asset: &str) -> String {
    format!("https://github.com/{repo}/releases/download/{tag}/{asset}")
}

/// Die URL des `latest`-Release-Endpunkts der GitHub-API.
pub fn latest_api_url(repo: &str) -> String {
    format!("https://api.github.com/repos/{repo}/releases/latest")
}

/// Returns the API's raw tag. Validate it with [`normalisiere_tag`] or
/// [`ziel_tag`] before using it in a download URL.
fn latest_release_tag(net: &dyn Netz) -> Result<String, String> {
    let url = latest_api_url(REPO);
    if !url.starts_with("https://api.github.com/") {
        return Err(format!(
            "Internal error: {url} does not point to api.github.com."
        ));
    }
    let body = net.text(&url)?;
    tag_aus_release_json(&body).ok_or_else(|| "GitHub response lacks a valid `tag_name`.".into())
}

/// The tag of the latest stable release, from the redirect of its web page. The
/// redirect itself is never followed; it must name a release of [`REPO`].
/// Any other answer of the page is an error. The GitHub API, which limits
/// anonymous requests per IP address, is asked only without an answer.
pub(crate) fn latest_tag(net: &dyn Netz) -> Result<String, String> {
    let latest = format!("https://github.com/{REPO}/releases/latest");
    let tag = match net.redirect(&latest) {
        Ok(target) => target
            .as_deref()
            .and_then(|url| url.strip_prefix(&format!("https://github.com/{REPO}/releases/tag/")))
            .ok_or_else(|| format!("{latest} does not lead to a release of {REPO}."))?
            .to_string(),
        Err(page) => latest_release_tag(net).map_err(|api| format!("{page}; {api}"))?,
    };
    normalisiere_tag(&tag).map_err(|_| "GitHub returned an invalid release tag.".into())
}

/// Der einzige I/O-Port des Moduls: HTTP-Text/-Bytes abrufen. Zwei reale
/// Implementierungen — [`UreqNetz`] (Feature `upgrade`) und `FakeNetz` in den
/// Tests dieses Moduls — rechtfertigen den Trait an dieser schmalen Stelle.
pub trait Netz {
    fn text(&self, url: &str) -> Result<String, String>;
    fn bytes(&self, url: &str) -> Result<Vec<u8>, String>;

    /// Where `url` redirects to, without a request to the target. `Ok(None)`:
    /// the server answered with something else than a redirect. `Err`: no
    /// answer, or an adapter that cannot tell (the default).
    fn redirect(&self, url: &str) -> Result<Option<String>, String> {
        Err(format!("{url}: this adapter does not report redirects"))
    }
}

/// Ergebnis von [`ziel_tag`]: entweder ist die laufende Version bereits die
/// richtige, oder es gibt ein konkretes Ziel-Tag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entscheidung {
    Aktuell,
    Wechsel(String),
}

/// Entscheidet, welches Release-Tag Ziel eines Upgrades ist.
///
/// Ohne `gewuenscht` gewinnt der neueste Release — aber nur, wenn er
/// tatsächlich NEUER ist als die laufende Version ([`ist_neuer`]; ansonsten
/// [`Entscheidung::Aktuell`]). Ein lokal gebauter Vorabstand (z. B.
/// `0.24.0-dev` gegen den letzten veröffentlichten Release `v0.23.0`) darf
/// durch ein blankes `agentkit --upgrade` nicht heimlich heruntergestuft
/// werden — wer explizit eine ältere Version will, nennt sie explizit über
/// `gewuenscht`. Mit `gewuenscht` ist der Nutzerwunsch bindend (auch ein
/// Downgrade), außer er entspricht exakt der laufenden Version — dann ist
/// ein "Wechsel" auf sich selbst sinnlos und es bleibt ebenfalls bei
/// `Aktuell`.
///
/// BEIDE Quellen laufen durch [`normalisiere_tag`] — auch der von GitHub
/// gemeldete `neuester`. Das ist keine Förmlichkeit: der Tag landet später im
/// PFAD der Download-URL ([`download_url`]). Ein Tag wie
/// `x/../../../fremdes/repo/releases/download/v1` würde die Domain-Prüfung
/// passieren und trotzdem ein fremdes Asset laden — genau die Umleitung, die
/// der selbst gebaute URL-Pfad verhindern soll (siehe Modul-Doku).
///
/// `neuester` ist `None`, wenn gar nicht erst abgefragt wurde — das ist nur
/// zusammen mit `gewuenscht` sinnvoll, weil dann schon feststeht, wohin es
/// geht. Ohne beides gibt es nichts zu entscheiden.
pub fn ziel_tag(
    aktuell: &str,
    gewuenscht: Option<&str>,
    neuester: Option<&str>,
) -> Result<Entscheidung, String> {
    let tag = match (gewuenscht, neuester) {
        (Some(wunsch), _) => normalisiere_tag(wunsch)?,
        (None, Some(n)) => {
            let tag = normalisiere_tag(n).map_err(|_| {
                format!("GitHub meldet das unbrauchbare Release-Tag „{n}“ — Abbruch.")
            })?;
            if !ist_neuer(version_von_tag(&tag), aktuell) {
                return Ok(Entscheidung::Aktuell);
            }
            tag
        }
        (None, None) => {
            return Err(
                "Interner Fehler: ohne Versionswunsch braucht es den neuesten Release-Tag."
                    .to_string(),
            )
        }
    };
    if version_von_tag(&tag) == aktuell {
        Ok(Entscheidung::Aktuell)
    } else {
        Ok(Entscheidung::Wechsel(tag))
    }
}

/// Der Ablageort der verdrängten alten Binary (`<ziel>.alt`). Das Namensschema
/// lebt nur hier, damit Tausch und Aufräumen nicht auseinanderlaufen.
/// Nur Windows braucht den Umweg (siehe [`ersetze_binary`]) — kein Test und
/// kein anderer Pfad ruft die Funktion auf, deshalb auch nur dort kompiliert.
#[cfg(windows)]
fn alt_pfad(ziel: &Path) -> PathBuf {
    let mut name = ziel.as_os_str().to_owned();
    name.push(".alt");
    PathBuf::from(name)
}

/// Anzahl der Versuche für [`mit_wiederholung`]. Mit Start-Backoff
/// [`WIEDERHOLUNG_START_BACKOFF_MS`] und Verdopplung bis zum Deckel
/// [`WIEDERHOLUNG_MAX_BACKOFF_MS`] ergibt das rund 3 Sekunden Gesamtwartezeit
/// (50+100+200+400+800+800+800 ms zwischen den 8 Versuchen).
#[cfg(windows)]
const WIEDERHOLUNG_MAX_VERSUCHE: u32 = 8;

/// Backoff vor dem zweiten Versuch von [`mit_wiederholung`].
#[cfg(windows)]
const WIEDERHOLUNG_START_BACKOFF_MS: u64 = 50;

/// Obergrenze für den Backoff zwischen zwei Versuchen von [`mit_wiederholung`].
#[cfg(windows)]
const WIEDERHOLUNG_MAX_BACKOFF_MS: u64 = 800;

/// Wiederholt eine Dateioperation, solange Windows sie mit einer transienten
/// Sperre abweist. Grund: der Speichermanager gibt die Image-Section einer
/// gerade beendeten Executable asynchron frei, und der Echtzeit-Virenscanner
/// schaut zusätzlich hinein. Ein `rename` direkt nach der
/// `--version`-Verifikation trifft dieses Fenster und scheitert mit
/// ERROR_SHARING_VIOLATION, obwohl kein Prozess mehr läuft. Wenige hundert
/// Millisekunden später klappt derselbe Aufruf.
///
/// Bewusst NICHT wiederholt wird ERROR_ACCESS_DENIED (5): fehlende Rechte
/// klären sich nicht durch Warten, und die Meldung soll sofort kommen.
#[cfg(windows)]
fn mit_wiederholung<T>(mut op: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    let mut backoff = WIEDERHOLUNG_START_BACKOFF_MS;
    let mut versuch = 0u32;
    loop {
        versuch += 1;
        match op() {
            Ok(wert) => return Ok(wert),
            Err(e) => {
                if !ist_transiente_sperre(&e) || versuch >= WIEDERHOLUNG_MAX_VERSUCHE {
                    return Err(e);
                }
                std::thread::sleep(std::time::Duration::from_millis(backoff));
                backoff = (backoff * 2).min(WIEDERHOLUNG_MAX_BACKOFF_MS);
            }
        }
    }
}

/// Erkennt eine transiente Dateisperre — ERROR_SHARING_VIOLATION (32) bzw.
/// ERROR_LOCK_VIOLATION (33).
///
/// Die zweite Bedingung ist kein Beiwerk: `std::io::Error::new` erzeugt IMMER
/// einen Custom-Fehler, dessen `raw_os_error()` `None` liefert. Sobald
/// [`mit_schritt`] den Fehler mit dem Schrittnamen angereichert hat, ist die
/// OS-Nummer also weg — [`mit_schritt`] hinterlegt die Sperre deshalb als
/// [`std::io::ErrorKind::WouldBlock`], und hier werden beide Formen erkannt.
///
/// Der rohe Code wird NUR unter Windows geprüft: 32/33 sind dort
/// ERROR_SHARING_VIOLATION/ERROR_LOCK_VIOLATION, unter Unix aber EPIPE/EDOM —
/// völlig andere Fehler, die diese Funktion sonst fälschlich als transiente
/// Sperre durchgehen ließe (diese Funktion selbst bleibt plattformübergreifend
/// aufrufbar, weil [`fuehre_upgrade_aus`] sie ungegated in der Fehlermeldung
/// benutzt).
fn ist_transiente_sperre(e: &std::io::Error) -> bool {
    #[cfg(windows)]
    let roher_code_ist_sperre = matches!(e.raw_os_error(), Some(32) | Some(33));
    #[cfg(not(windows))]
    let roher_code_ist_sperre = false;

    roher_code_ist_sperre || e.kind() == std::io::ErrorKind::WouldBlock
}

/// Reichert einen `io::Error` mit dem Namen des gescheiterten Schritts an —
/// [`ersetze_binary`] braucht das an zwei Stellen, damit die Fehlermeldung
/// sagt, ob das Beiseiteschieben der laufenden Binary oder das Einsetzen der
/// neuen gescheitert ist.
///
/// Eine transiente Sperre wird dabei auf [`std::io::ErrorKind::WouldBlock`]
/// abgebildet, sonst wäre sie nach dem Anreichern nicht mehr erkennbar: das
/// Anreichern über `io::Error::new` verwirft `raw_os_error()` (siehe
/// [`ist_transiente_sperre`]), und ERROR_SHARING_VIOLATION hat keine eigene
/// `ErrorKind`-Entsprechung — `kind()` wäre `Uncategorized`, der Hinweis in
/// [`fuehre_upgrade_aus`] käme nie.
#[cfg(windows)]
fn mit_schritt(e: std::io::Error, schritt: &str) -> std::io::Error {
    let art = if ist_transiente_sperre(&e) {
        std::io::ErrorKind::WouldBlock
    } else {
        e.kind()
    };
    std::io::Error::new(art, format!("{schritt}: {e}"))
}

/// Löscht die temporäre Download-Datei best-effort. Unter Windows über
/// [`mit_wiederholung`] — dieselbe transiente Sperre, die den `rename` in
/// [`ersetze_binary`] treffen kann, kann auch ein direktes `remove_file`
/// unmittelbar nach der `--version`-Verifikation treffen.
fn entferne_tmp_best_effort(tmp: &Path) {
    #[cfg(windows)]
    {
        let _ = mit_wiederholung(|| std::fs::remove_file(tmp));
    }
    #[cfg(unix)]
    {
        std::fs::remove_file(tmp).ok();
    }
}

/// Ab diesem Alter gilt eine `.agentkit-upgrade-*.tmp` als Leiche und nicht
/// mehr als die Arbeitsdatei eines parallel laufenden Upgrades. Ein Upgrade
/// braucht vom Schreiben der tmp bis zum Umbenennen Sekunden, nicht Minuten.
const TMP_LEICHE_AB: std::time::Duration = std::time::Duration::from_secs(600);

/// Räumt liegengebliebene `.agentkit-upgrade-*.tmp`-Dateien eines früher
/// abgebrochenen Laufs auf, BEVOR die eigene tmp geschrieben wird — sonst
/// hinterlässt ein Lauf, der an der Windows-Sperre scheitert, dauerhaft
/// zweistellige Megabytes im Installationsverzeichnis. Best-effort: eine noch
/// gesperrte Datei wird einfach übersprungen, nicht als Fehler gemeldet.
///
/// Das Altersfenster [`TMP_LEICHE_AB`] ist kein Beiwerk: der Dateiname trägt
/// die PID, gerade damit sich zwei gleichzeitige Läufe nicht ins Gehege
/// kommen. Ohne die Prüfung zöge ein zweiter Lauf dem ersten die eben
/// geschriebene tmp unter den Füssen weg — der erste scheiterte dann an der
/// Verifikation oder, schlimmer, unter Windows erst beim `rename` nach dem
/// Beiseiteschieben der laufenden Binary. Eine Datei, die niemand mehr
/// anfasst, ist dagegen nach zehn Minuten sicher verwaist.
///
/// `mindestalter` ist Parameter statt Konstante, damit der Test beide Seiten
/// prüfen kann, ohne eine Datei künstlich altern zu lassen — dafür gäbe es in
/// der Standardbibliothek keinen Weg, und eine Crate nur fürs Setzen einer
/// mtime wäre der teuerste denkbare Preis für einen Test.
fn raeume_alte_tmp_dateien(dir: &Path, mindestalter: std::time::Duration) {
    let Ok(eintraege) = std::fs::read_dir(dir) else {
        return;
    };
    for eintrag in eintraege.flatten() {
        let name = eintrag.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(".agentkit-upgrade-") && name.ends_with(".tmp") {
            // Ohne lesbares Alter wird nicht gelöscht: lieber eine Leiche zu
            // viel als die Arbeitsdatei eines fremden Laufs.
            let alt_genug = eintrag
                .metadata()
                .and_then(|m| m.modified())
                .is_ok_and(|m| m.elapsed().is_ok_and(|d| d >= mindestalter));
            if !alt_genug {
                continue;
            }
            std::fs::remove_file(eintrag.path()).ok();
        }
    }
}

/// Ersetzt die laufende Binary `ziel` durch die neu heruntergeladene `tmp`
/// (beide im selben Verzeichnis, damit der abschließende `rename` atomar
/// bleibt).
///
/// Unix erlaubt das Überschreiben einer laufenden Executable direkt
/// (`rename` ist atomar, das offene Datei-Handle des laufenden Prozesses
/// bleibt gültig). Windows sperrt die Datei der laufenden Executable gegen
/// Löschen/Ersetzen, nicht aber gegen Umbenennen — daher der Umweg über
/// `ziel.alt`: `ziel` -> `ziel.alt` (macht den Namen frei), `tmp` -> `ziel`,
/// dann `ziel.alt` best-effort löschen (das Betriebssystem gibt die Sperre
/// oft erst nach Prozessende frei). Liegt `ziel.alt` danach noch da, liefert
/// die Funktion ihren Pfad zurück, damit der Aufrufer einen Hinweis ausgeben
/// kann.
///
/// Schlägt unter Windows der zweite `rename` (`tmp` -> `ziel`) fehl, würde
/// `ziel` sonst ersatzlos verschwinden (nur `ziel.alt` bliebe übrig) — die
/// Funktion rollt deshalb zurück (`ziel.alt` -> `ziel`) und gibt den
/// URSPRÜNGLICHEN Fehler des zweiten `rename` zurück. Nur wenn auch das
/// Rollback scheitert, tritt dieser Fehler hinter einen eigenen mit
/// [`std::io::ErrorKind::Other`] zurück: dann ist die Installation
/// unbrauchbar, und der Aufrufer erkennt genau daran, dass er sie nicht mehr
/// als „unverändert" melden darf.
///
/// Der Aufrufer ist dafür verantwortlich, die Ausführungsrechte von `tmp`
/// VOR diesem Aufruf zu setzen (unter Unix z. B. `chmod 0o755`) — diese
/// Funktion setzt keine Berechtigungen mehr.
pub fn ersetze_binary(ziel: &Path, tmp: &Path) -> std::io::Result<Option<PathBuf>> {
    #[cfg(unix)]
    {
        std::fs::rename(tmp, ziel)?;
        Ok(None)
    }
    #[cfg(windows)]
    {
        let alt = alt_pfad(ziel);
        // Rest eines früher abgebrochenen Upgrades wegräumen: `rename` scheitert
        // unter Windows, wenn das Ziel schon existiert. Best-effort — hält die
        // Sperre einer noch laufenden alten Instanz die Datei fest, schlägt erst
        // der `rename` darunter fehl, und zwar mit der aussagekräftigeren Meldung.
        std::fs::remove_file(&alt).ok();
        mit_wiederholung(|| std::fs::rename(ziel, &alt))
            .map_err(|e| mit_schritt(e, "laufende Binary beiseiteschieben"))?;
        if let Err(e) = mit_wiederholung(|| std::fs::rename(tmp, ziel)) {
            // Der Rollback bekommt dieselbe Wiederholung wie der Hinweg: hier
            // steht das Schlimmste auf dem Spiel, was dieser Funktion passieren
            // kann. Die laufende Binary liegt in diesem Moment unter `alt`, am
            // Zielnamen liegt NICHTS — scheitert der Rückweg, bleibt eine
            // Installation ohne `agentkit` zurück.
            if mit_wiederholung(|| std::fs::rename(&alt, ziel)).is_err() {
                // Der ursprüngliche Fehler tritt hier zurück: dass das Upgrade
                // nicht geklappt hat, ist die kleinere Nachricht als dass die
                // Installation gerade unbrauchbar ist.
                return Err(std::io::Error::other(format!(
                    "neue Binary einsetzen: {e} — und die alte Binary liess sich \
                     nicht zurückbenennen. Die Installation ist unvollständig: \
                     {} muss von Hand nach {} zurückbenannt werden",
                    alt.display(),
                    ziel.display()
                )));
            }
            return Err(mit_schritt(e, "neue Binary einsetzen"));
        }
        // Hier bewusst OHNE Wiederholung: `alt` ist das Image des noch
        // laufenden Prozesses, ein Fehlschlag ist der Normalfall (siehe oben).
        // Ein Scanner, der die Sperre als ERROR_SHARING_VIOLATION meldet,
        // liesse jedes ERFOLGREICHE Upgrade drei Sekunden hängen, bevor die
        // Erfolgsmeldung erscheint — für ein Aufräumen, das ohnehin scheitern
        // darf.
        match std::fs::remove_file(&alt) {
            Ok(()) => Ok(None),
            Err(_) => Ok(Some(alt)),
        }
    }
}

/// Name of the checksum file every release carries (`sha256sum` format, see
/// `.github/workflows/release.yml`, step "Generate SHA256SUMS").
pub const CHECKSUM_FILE: &str = "SHA256SUMS";

/// Reads the expected SHA-256 of `asset` from a `SHA256SUMS` body.
///
/// Same rules as `action.yml` and `scripts/agentkit_setup.ps1`: one entry per
/// line, `<hash> <name>` or `<hash> *<name>` (`sha256sum` text/binary mode),
/// hash and name separated by any whitespace (spaces or tabs, as awk splits in
/// `action.yml`), the name must match exactly, the first entry for the name
/// wins — a later duplicate is ignored even if it would match. Unlike those two, an
/// entry for `asset` whose hash is not exactly 64 hex characters is an error
/// rather than skipped — the result is the same (abort), the message is clearer.
/// Lines naming other assets are not checked: they are none of our business.
pub fn expected_checksum(sums: &str, asset: &str) -> Result<String, String> {
    for line in sums.lines() {
        let Some((hash, rest)) = line.trim().split_once(char::is_whitespace) else {
            continue;
        };
        // Like awk's `$2` in `action.yml`: any run of whitespace (spaces or
        // tabs) separates hash and name, then an optional `*` (binary mode).
        let rest = rest.trim_start();
        let name = rest.strip_prefix('*').unwrap_or(rest);
        if name != asset {
            continue;
        }
        if hash.len() != 64 || !hash.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(format!(
                "{CHECKSUM_FILE} of the release has a malformed entry for {asset} \
                 (expected 64 hex characters)."
            ));
        }
        return Ok(hash.to_ascii_lowercase());
    }
    Err(format!(
        "{CHECKSUM_FILE} of the release has no entry for {asset}."
    ))
}

/// SHA-256 of `bytes` as lowercase hex.
#[cfg(feature = "upgrade")]
fn sha256_hex(bytes: &[u8]) -> Result<String, String> {
    use sha2::Digest;
    Ok(format!("{:x}", sha2::Sha256::digest(bytes)))
}

/// A caller supplying its own network adapter still needs SHA-256 support.
#[cfg(not(feature = "upgrade"))]
fn sha256_hex(_bytes: &[u8]) -> Result<String, String> {
    Err("This build has no SHA-256 support (feature `upgrade`).".to_string())
}

/// Check the bytes against `SHA256SUMS` from the same tag as the asset.
pub(crate) fn verify_checksum(
    net: &dyn Netz,
    tag: &str,
    asset: &str,
    bytes: &[u8],
) -> Result<(), String> {
    let sums_url = download_url(REPO, tag, CHECKSUM_FILE);
    let sums = net
        .text(&sums_url)
        .map_err(|e| format!("Could not fetch {CHECKSUM_FILE} from {sums_url}: {e}."))?;
    let expected = expected_checksum(&sums, asset)?;
    let actual = sha256_hex(bytes)?;
    if actual != expected {
        return Err(format!(
            "Checksum mismatch for {asset} (expected {expected}, got {actual})."
        ));
    }
    Ok(())
}

/// Obergrenze für einen Release-Asset-Download — ein Vielfaches der
/// tatsächlichen Binary-Größe, reine Absicherung gegen eine verunglückte
/// Antwort. [`UreqNetz`] begrenzt damit schon beim Lesen der Antwort, statt
/// erst danach zu prüfen.
const MAX_GROESSE: usize = 200 * 1024 * 1024;
/// Untergrenze — eine echte Binary ist um Größenordnungen größer; alles
/// darunter ist mit Sicherheit keine ausführbare Datei (z. B. eine
/// HTML-Fehlerseite).
const MIN_GROESSE: usize = 1024;

/// Meldet `--version` GENAU die erwartete Version (`agentkit 1.2.3`)?
///
/// Exakt statt `contains`: `0.3.10` enthält `0.3.1`, ein falsches Asset ginge
/// sonst als das gewünschte durch.
fn version_passt(stdout: &str, erwartet: &str) -> bool {
    stdout.trim().strip_prefix("agentkit ") == Some(erwartet)
}

/// Gibt der neuen Datei die Rechte der Binary, die sie ersetzt. Ein festes
/// `0o755` machte eine bewusst enger installierte Binary (`0o700`) nach dem
/// Upgrade für alle ausführbar.
#[cfg(unix)]
fn uebernimm_rechte(alt: &Path, neu: &Path) -> Result<(), String> {
    let rechte = std::fs::metadata(alt)
        .map_err(|e| format!("Berechtigungen von {} nicht lesbar: {e}", alt.display()))?
        .permissions();
    std::fs::set_permissions(neu, rechte)
        .map_err(|e| format!("Berechtigungen von {} nicht setzbar: {e}", neu.display()))
}

/// Orchestrates the whole upgrade: choose the asset, resolve the target tag,
/// download, check the checksum, verify, replace.
///
/// With [`Entscheidung::Aktuell`] nothing is downloaded. The download is
/// checked against the release's `SHA256SUMS` before it is written to disk
/// (see [`verify_checksum`]); any failure there aborts with the running
/// binary untouched. Then `<tmp> --version` verifies the file BEFORE the
/// running binary is touched — if that fails, the running binary stays
/// unchanged and the temporary file is deleted.
pub fn fuehre_upgrade_aus(
    gewuenscht: Option<&str>,
    netz: &dyn Netz,
    eigener_pfad: &Path,
    mit_tui: bool,
    os: &str,
    arch: &str,
) -> Result<String, String> {
    upgrade_with_libc(gewuenscht, netz, eigener_pfad, mit_tui, os, arch, false)
}

/// Like [`fuehre_upgrade_aus`], for a build against the C library `musl`
/// names (see [`asset_name_for_libc`]): a static musl build passes
/// `cfg!(target_env = "musl")` and so stays on the musl asset.
pub fn upgrade_with_libc(
    gewuenscht: Option<&str>,
    netz: &dyn Netz,
    eigener_pfad: &Path,
    mit_tui: bool,
    os: &str,
    arch: &str,
    musl: bool,
) -> Result<String, String> {
    let asset = asset_name_for_libc(os, arch, musl, mit_tui)?;
    let aktuell = env!("CARGO_PKG_VERSION");

    // Der neueste Release wird NUR abgefragt, wenn er die Entscheidung auch
    // trifft. Mit ausdrücklichem Wunsch steht das Ziel schon fest.
    // Nebeneffekt: eine unsinnige Versionsangabe fällt ohne jeden Netzaufruf auf.
    let neuester_tag = match gewuenscht {
        Some(_) => None,
        None => {
            eprintln!("Suche neueste Version …");
            Some(latest_tag(netz)?)
        }
    };

    let ziel_tag_str = match ziel_tag(aktuell, gewuenscht, neuester_tag.as_deref())? {
        Entscheidung::Aktuell => return Ok(format!("agentkit ist bereits aktuell (v{aktuell}).")),
        Entscheidung::Wechsel(tag) => tag,
    };

    eprintln!("Lade {asset} …");
    let url = download_url(REPO, &ziel_tag_str, asset);
    // Struktureller Selbstschutz gegen eine künftige Änderung an `download_url`:
    // ohne diese Domain würde `netz.bytes` nie aufgerufen.
    if !url.starts_with("https://github.com/") {
        return Err(format!(
            "Interner Fehler: URL {url} zeigt nicht auf github.com."
        ));
    }
    let bytes = netz.bytes(&url)?;
    if bytes.len() < MIN_GROESSE {
        return Err(format!(
            "Heruntergeladene Datei ist verdächtig klein ({} Bytes) — Abbruch.",
            bytes.len()
        ));
    }
    if bytes.len() > MAX_GROESSE {
        return Err(format!(
            "Heruntergeladene Datei ist zu groß ({} Bytes) — Abbruch.",
            bytes.len()
        ));
    }

    // Before anything touches the disk: an unverified download is never
    // written, run (`--version` below) or installed.
    eprintln!("Checking {asset} against {CHECKSUM_FILE} …");
    verify_checksum(netz, &ziel_tag_str, asset, &bytes)
        .map_err(|e| format!("{e} Upgrade aborted. The running binary is unchanged."))?;

    let eltern = eigener_pfad
        .parent()
        .ok_or_else(|| "Eigener Pfad hat kein Elternverzeichnis.".to_string())?;
    // Rest eines früher abgebrochenen Laufs wegräumen, bevor die eigene tmp
    // geschrieben wird — die eigene tmp existiert an dieser Stelle noch nicht,
    // es kann also nichts Eigenes getroffen werden.
    raeume_alte_tmp_dateien(eltern, TMP_LEICHE_AB);
    let tmp = eltern.join(format!(".agentkit-upgrade-{}.tmp", std::process::id()));
    std::fs::write(&tmp, &bytes).map_err(|e| format!("Temporäre Datei nicht schreibbar: {e}"))?;

    #[cfg(unix)]
    {
        // Wird für den `--version`-Aufruf unten gebraucht — ein Fehlschlag hier
        // ist kein best-effort-Fall, sondern ein harter Abbruch (die Datei wäre
        // sonst gar nicht ausführbar).
        uebernimm_rechte(eigener_pfad, &tmp)?;
    }

    eprintln!("Prüfe heruntergeladene Datei …");
    let erwartete_version = version_von_tag(&ziel_tag_str);
    let verifiziert = std::process::Command::new(&tmp)
        .arg("--version")
        .output()
        .is_ok_and(|out| version_passt(&String::from_utf8_lossy(&out.stdout), erwartete_version));
    if !verifiziert {
        entferne_tmp_best_effort(&tmp);
        return Err(format!(
            "Verifikation fehlgeschlagen (erwartet: `agentkit {erwartete_version}` in \
             `--version`). Laufende Binary unverändert."
        ));
    }

    eprintln!("Ersetze Binary …");
    let alt = ersetze_binary(eigener_pfad, &tmp).map_err(|e| {
        // Best-effort aufräumen — die temporäre Datei nützt nach einem
        // gescheiterten Tausch niemandem mehr.
        entferne_tmp_best_effort(&tmp);
        // „unverändert" gilt für jeden Fehlerweg ausser dem einen, bei dem auch
        // der Rollback scheiterte — dort trüge die Zusicherung den Nutzer über
        // eine unbrauchbare Installation hinweg. `ErrorKind::Other` markiert
        // genau diesen Fall: `ersetze_binary` erzeugt ihn nur dort über
        // `io::Error::other`, während jeder echte Datei-Fehler seine
        // OS-Kategorie behält (`from_raw_os_error` liefert nie `Other`).
        let basis = if e.kind() == std::io::ErrorKind::Other {
            format!("Ersetzen fehlgeschlagen: {e}.")
        } else {
            format!("Ersetzen fehlgeschlagen: {e}. Die laufende Binary ist unverändert.")
        };
        // Der Rechte-Hinweis passt nur, wenn der Fehler tatsächlich nach
        // fehlenden Rechten aussieht — bei einer transienten Sperre (Windows
        // ERROR_SHARING_VIOLATION/ERROR_LOCK_VIOLATION) würde er den Nutzer in
        // eine Admin-Shell schicken, wo es genauso scheitert.
        let hinweis = if e.kind() == std::io::ErrorKind::PermissionDenied {
            " Bei fehlenden Rechten hilft eine erhöhte Rechte-Shell (`sudo` unter \
             Unix bzw. eine Administrator-Shell unter Windows)."
        } else if ist_transiente_sperre(&e) {
            " Die Datei war trotz mehrfacher Wiederholung belegt — typischerweise \
             ein Virenscanner oder eine noch laufende zweite agentkit-Instanz; \
             nach dem Schließen laufender agentkit-Prozesse erneut versuchen."
        } else {
            ""
        };
        format!("{basis}{hinweis}")
    })?;

    let mut erfolg = format!("agentkit auf {ziel_tag_str} aktualisiert.");
    if let Some(alt_pfad) = alt {
        erfolg.push_str(&format!(
            " Die alte Datei liegt noch unter {} — kann manuell gelöscht werden.",
            alt_pfad.display()
        ));
    }
    Ok(erfolg)
}

/// Der echte HTTP-Adapter über `ureq` (synchron, wie überall in diesem Repo).
#[cfg(feature = "upgrade")]
pub struct UreqNetz;

#[cfg(feature = "upgrade")]
impl Netz for UreqNetz {
    fn text(&self, url: &str) -> Result<String, String> {
        let buf = self.begrenzt_lesen(url)?;
        String::from_utf8(buf).map_err(|e| format!("Antwort von {url} nicht lesbar: {e}"))
    }

    fn bytes(&self, url: &str) -> Result<Vec<u8>, String> {
        self.begrenzt_lesen(url)
    }

    fn redirect(&self, url: &str) -> Result<Option<String>, String> {
        // Only the header matters, so HEAD saves the page itself.
        match Self::request("HEAD", url, 0).call() {
            Ok(answer) if (300..400).contains(&answer.status()) => {
                Ok(answer.header("Location").map(str::to_string))
            }
            // A proxy may let only GET through. That says nothing about the page.
            Err(ureq::Error::Status(status @ (405 | 501), _)) => Err(format!(
                "{url} does not take a HEAD request (HTTP {status})"
            )),
            Ok(_) | Err(ureq::Error::Status(..)) => Ok(None),
            Err(e) => Err(format!("Request to {url} failed: {e}")),
        }
    }
}

#[cfg(feature = "upgrade")]
impl UreqNetz {
    /// GitHub verlangt einen `User-Agent`; die API würde die Anfrage sonst
    /// ablehnen.
    fn request(method: &str, url: &str, redirects: u32) -> ureq::Request {
        ureq::AgentBuilder::new()
            .timeout_connect(std::time::Duration::from_secs(10))
            .timeout(std::time::Duration::from_secs(120))
            .redirects(redirects)
            .build()
            .request(method, url)
            .set(
                "User-Agent",
                &format!("agentkit/{}", env!("CARGO_PKG_VERSION")),
            )
    }

    fn anfrage(&self, url: &str) -> Result<ureq::Response, String> {
        // Five redirects are ureq's default.
        Self::request("GET", url, 5)
            .call()
            .map_err(|e| format!("Anfrage an {url} fehlgeschlagen: {e}"))
    }

    /// Liest die Antwort auf `url` als Bytes, aber begrenzt auf `MAX_GROESSE`
    /// (+1 Byte, um ein Überschreiten zu erkennen) — schützt vor einem
    /// unbegrenzten Download, statt die Größe erst NACH vollständigem
    /// Puffern zu prüfen.
    fn begrenzt_lesen(&self, url: &str) -> Result<Vec<u8>, String> {
        use std::io::Read;
        let mut buf = Vec::new();
        self.anfrage(url)?
            .into_reader()
            .take(MAX_GROESSE as u64 + 1)
            .read_to_end(&mut buf)
            .map_err(|e| format!("Antwort von {url} nicht lesbar: {e}"))?;
        if buf.len() > MAX_GROESSE {
            return Err(format!(
                "Antwort von {url} überschreitet die Größengrenze ({MAX_GROESSE} Bytes) — Abbruch."
            ));
        }
        Ok(buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ------------------------------------------------------------ asset_name

    /// Alle vier unterstützten Linux/Windows-Kombinationen liefern den
    /// erwarteten, unversionierten Asset-Namen aus `release.yml`.
    #[test]
    fn asset_name_liefert_alle_vier_gueltigen_kombinationen() {
        assert_eq!(
            asset_name("linux", "x86_64", true),
            Ok("agentkit-linux-x86_64")
        );
        assert_eq!(
            asset_name("linux", "x86_64", false),
            Ok("agentkit-cli-linux-x86_64")
        );
        assert_eq!(
            asset_name("windows", "x86_64", true),
            Ok("agentkit-windows-x86_64.exe")
        );
        assert_eq!(
            asset_name("windows", "x86_64", false),
            Ok("agentkit-cli-windows-x86_64.exe")
        );
    }

    #[test]
    fn asset_name_returns_macos_x86_64_tui_asset() {
        assert_eq!(
            asset_name("macos", "x86_64", true),
            Ok("agentkit-macos-x86_64")
        );
    }

    #[test]
    fn asset_name_returns_linux_aarch64_tui_asset() {
        assert_eq!(
            asset_name("linux", "aarch64", true),
            Ok("agentkit-linux-aarch64")
        );
    }

    /// macOS (Intel and Apple Silicon) and Linux on aarch64 map to their own,
    /// distinct, unversioned assets (#291).
    #[test]
    fn asset_name_maps_macos_and_aarch64() {
        let cases = [
            ("linux", "aarch64", true, "agentkit-linux-aarch64"),
            ("linux", "aarch64", false, "agentkit-cli-linux-aarch64"),
            ("macos", "x86_64", true, "agentkit-macos-x86_64"),
            ("macos", "x86_64", false, "agentkit-cli-macos-x86_64"),
            ("macos", "aarch64", true, "agentkit-macos-aarch64"),
            ("macos", "aarch64", false, "agentkit-cli-macos-aarch64"),
        ];
        for (os, arch, tui, expected) in cases {
            assert_eq!(asset_name(os, arch, tui), Ok(expected), "{os}/{arch}/{tui}");
        }
    }

    /// Combinations without a release asset stay a hard error that names the
    /// platform and points to the source build.
    #[test]
    fn asset_name_rejects_platforms_without_asset() {
        for (os, arch) in [
            ("windows", "aarch64"),
            ("linux", "x86"),
            ("freebsd", "x86_64"),
            ("macos", "arm"),
        ] {
            let err = asset_name(os, arch, true).unwrap_err();
            assert!(err.contains(&format!("{os}/{arch}")), "{err}");
            assert!(err.contains("cargo install"), "{err}");
        }
    }

    /// Every supported combination has its own asset name: a new platform must
    /// never reuse an existing download.
    #[test]
    fn asset_names_are_distinct() {
        let mut names = Vec::new();
        for os in ["linux", "windows", "macos"] {
            for arch in ["x86_64", "aarch64"] {
                for tui in [true, false] {
                    if let Ok(name) = asset_name(os, arch, tui) {
                        names.push(name);
                    }
                }
            }
        }
        assert_eq!(names.len(), 10);
        let mut unique = names.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), names.len(), "{names:?}");
    }

    /// A static musl build picks the musl asset of its variant (#292).
    #[test]
    fn asset_name_for_libc_maps_musl_on_linux_x86_64() {
        assert_eq!(
            asset_name_for_libc("linux", "x86_64", true, true),
            Ok("agentkit-linux-x86_64-musl")
        );
        assert_eq!(
            asset_name_for_libc("linux", "x86_64", true, false),
            Ok("agentkit-cli-linux-x86_64-musl")
        );
    }

    /// Without musl, `asset_name_for_libc` is exactly `asset_name`.
    #[test]
    fn asset_name_for_libc_without_musl_equals_asset_name() {
        for os in ["linux", "windows", "macos", "freebsd"] {
            for arch in ["x86_64", "aarch64", "x86"] {
                for tui in [true, false] {
                    assert_eq!(
                        asset_name_for_libc(os, arch, false, tui),
                        asset_name(os, arch, tui),
                        "{os}/{arch}/{tui}"
                    );
                }
            }
        }
    }

    /// A musl build on a platform without a musl asset is a hard error. It
    /// never falls back to the glibc asset, which would not start there.
    #[test]
    fn asset_name_for_libc_rejects_musl_without_asset() {
        for (os, arch) in [
            ("linux", "aarch64"),
            ("macos", "x86_64"),
            ("windows", "x86_64"),
        ] {
            for tui in [true, false] {
                let err = asset_name_for_libc(os, arch, true, tui).unwrap_err();
                assert!(err.contains("musl"), "{err}");
                assert!(err.contains(&format!("{os}/{arch}")), "{err}");
                assert!(err.contains("cargo install"), "{err}");
            }
        }
    }

    /// The musl asset names are distinct from every glibc asset name.
    #[test]
    fn musl_asset_names_do_not_reuse_existing_names() {
        for tui in [true, false] {
            let musl = asset_name_for_libc("linux", "x86_64", true, tui).unwrap();
            for os in ["linux", "windows", "macos"] {
                for arch in ["x86_64", "aarch64"] {
                    for t in [true, false] {
                        assert_ne!(Ok(musl), asset_name(os, arch, t));
                    }
                }
            }
        }
    }

    // ------------------------------------------------------- normalisiere_tag

    #[test]
    fn normalisiere_tag_akzeptiert_mit_und_ohne_v() {
        assert_eq!(normalisiere_tag("1.2.3"), Ok("v1.2.3".to_string()));
        assert_eq!(normalisiere_tag("v1.2.3"), Ok("v1.2.3".to_string()));
    }

    #[test]
    fn normalisiere_tag_akzeptiert_suffix() {
        assert_eq!(
            normalisiere_tag("1.2.3-beta.1"),
            Ok("v1.2.3-beta.1".to_string())
        );
        assert_eq!(
            normalisiere_tag("v1.2.3-beta.1"),
            Ok("v1.2.3-beta.1".to_string())
        );
    }

    /// Ungültige Eingaben — insbesondere solche, die eine URL manipulieren
    /// könnten (`/`, `..`, Leerraum) — werden abgelehnt, nicht durchgelassen.
    #[test]
    fn normalisiere_tag_lehnt_ungueltiges_ab() {
        for eingabe in ["1.2", "abc", "../x", "1.2.3/../..", "1.2.3 --foo", ""] {
            assert!(
                normalisiere_tag(eingabe).is_err(),
                "sollte abgelehnt werden: {eingabe:?}"
            );
        }
    }

    // --------------------------------------------------- tag_aus_release_json

    #[test]
    fn tag_aus_release_json_liest_echtes_api_fragment() {
        let json = r#"{
            "url": "https://api.github.com/repos/rudi77/agentkit_rs/releases/123",
            "tag_name": "v0.23.0",
            "name": "v0.23.0",
            "draft": false,
            "prerelease": false,
            "assets": [{"name": "agentkit-linux-x86_64", "browser_download_url": "https://objects.githubusercontent.com/evil"}]
        }"#;
        assert_eq!(tag_aus_release_json(json), Some("v0.23.0".to_string()));
    }

    #[test]
    fn tag_aus_release_json_liefert_none_bei_kaputtem_json() {
        assert_eq!(tag_aus_release_json("{ das ist kein json"), None);
        assert_eq!(tag_aus_release_json(""), None);
        assert_eq!(tag_aus_release_json("{}"), None);
    }

    // ---------------------------------------------------------- ist_neuer

    #[test]
    fn ist_neuer_vergleicht_numerisch_nicht_lexikographisch() {
        assert!(ist_neuer("0.10.0", "0.9.0"));
        assert!(!ist_neuer("0.9.0", "0.10.0"));
        assert!(ist_neuer("1.2.3", "1.2.2"));
        assert!(!ist_neuer("1.2.3", "1.2.3"));
        assert!(!ist_neuer("abc", "1.2.3"));
    }

    #[test]
    fn ist_neuer_stuft_finalen_release_ueber_seinen_release_candidate() {
        assert!(ist_neuer("0.33.0", "0.33.0-rc.1"));
        assert!(!ist_neuer("0.33.0-rc.1", "0.33.0"));
        assert!(ist_neuer("0.33.0-rc.1", "0.32.0"));
        assert!(!ist_neuer("0.32.0", "0.33.0-rc.1"));
        assert!(!ist_neuer("0.33.0-rc.2", "0.33.0-rc.1"));
    }

    // ------------------------------------------------------------- ziel_tag

    #[test]
    fn ziel_tag_ohne_wunsch_und_gleich_bleibt_aktuell() {
        assert_eq!(
            ziel_tag("1.2.3", None, Some("v1.2.3")),
            Ok(Entscheidung::Aktuell)
        );
    }

    #[test]
    fn ziel_tag_ohne_wunsch_und_neuer_wechselt() {
        assert_eq!(
            ziel_tag("1.2.3", None, Some("v1.3.0")),
            Ok(Entscheidung::Wechsel("v1.3.0".to_string()))
        );
    }

    /// Befund 3: ohne expliziten Wunsch darf ein ÄLTERER "neuester" Release
    /// (z. B. weil lokal ein Vorabstand wie `1.2.3-dev` läuft, der neuer ist
    /// als der letzte veröffentlichte Tag) nicht zu einem stillen Downgrade
    /// führen — `agentkit --upgrade` ohne Argument bleibt dann bei `Aktuell`.
    #[test]
    fn ziel_tag_ohne_wunsch_und_aelterer_neuester_bleibt_aktuell() {
        assert_eq!(
            ziel_tag("1.2.3", None, Some("v1.0.0")),
            Ok(Entscheidung::Aktuell)
        );
    }

    #[test]
    fn ziel_tag_mit_wunsch_gleich_aktueller_version_bleibt_aktuell() {
        assert_eq!(
            ziel_tag("1.2.3", Some("1.2.3"), Some("v1.9.0")),
            Ok(Entscheidung::Aktuell)
        );
        assert_eq!(
            ziel_tag("1.2.3", Some("v1.2.3"), Some("v1.9.0")),
            Ok(Entscheidung::Aktuell)
        );
    }

    /// Ein expliziter Wunsch ist bindend — auch ein Downgrade oder derselbe
    /// Stand wie der neueste Release, solange er von der LAUFENDEN Version
    /// abweicht.
    #[test]
    fn ziel_tag_mit_abweichendem_wunsch_wechselt_immer() {
        assert_eq!(
            ziel_tag("1.2.3", Some("1.0.0"), Some("v1.9.0")),
            Ok(Entscheidung::Wechsel("v1.0.0".to_string()))
        );
        assert_eq!(
            ziel_tag("1.2.3", Some("1.9.0"), Some("v1.9.0")),
            Ok(Entscheidung::Wechsel("v1.9.0".to_string()))
        );
        assert_eq!(
            ziel_tag("1.2.3", Some("9.0.0"), Some("v1.9.0")),
            Ok(Entscheidung::Wechsel("v9.0.0".to_string()))
        );
    }

    /// Der von GitHub gemeldete Tag ist KEINE vertrauenswürdige Eingabe: er
    /// landet im Pfad der Download-URL. Ein Tag mit Pfadanteilen würde die
    /// Domain-Prüfung passieren und trotzdem ein fremdes Asset laden — er muss
    /// deshalb genauso abgelehnt werden wie eine unsinnige Nutzereingabe.
    #[test]
    fn ziel_tag_lehnt_manipulierten_neuesten_tag_ab() {
        for boesartig in [
            "x/../../../fremdes/repo/releases/download/v1",
            "v1.2.3/../../..",
            "v1.2.3?token=abc",
            "latest",
        ] {
            let fehler = ziel_tag("1.2.3", None, Some(boesartig))
                .expect_err("manipulierter Tag muss abgelehnt werden");
            assert!(
                fehler.contains("unbrauchbare Release-Tag"),
                "unerwartete Meldung für {boesartig:?}: {fehler}"
            );
        }
    }

    /// Ohne Wunsch UND ohne abgefragten Tag gibt es nichts zu entscheiden —
    /// das ist ein Programmierfehler des Aufrufers, kein Nutzerfehler.
    #[test]
    fn ziel_tag_ohne_jede_quelle_ist_ein_interner_fehler() {
        let fehler = ziel_tag("1.2.3", None, None).expect_err("muss fehlschlagen");
        assert!(fehler.contains("Interner Fehler"), "Meldung: {fehler}");
    }

    // ------------------------------------------------ download_url/api_url

    #[test]
    fn download_url_und_latest_api_url_sind_https_github() {
        assert_eq!(
            download_url("rudi77/agentkit_rs", "v1.2.3", "agentkit-linux-x86_64"),
            "https://github.com/rudi77/agentkit_rs/releases/download/v1.2.3/agentkit-linux-x86_64"
        );
        assert_eq!(
            latest_api_url("rudi77/agentkit_rs"),
            "https://api.github.com/repos/rudi77/agentkit_rs/releases/latest"
        );
    }

    // ------------------------------------------------------------ ersetze_binary

    /// Eindeutiger Pfad je Aufruf (Prozess-ID + Zähler), damit parallele
    /// Testläufe sich nicht gegenseitig die Dateien wegziehen.
    ///
    /// Die Datei liegt in einem EIGENEN Unterverzeichnis, nicht direkt im
    /// System-Temp. Der Grund ist scharf: ein Aufräumen über
    /// `remove_dir_all(pfad.parent())` — naheliegend und hier auch benutzt —
    /// träfe sonst `std::env::temp_dir()` selbst und löschte rekursiv das
    /// halbe Temp-Verzeichnis des Nutzers. Mit eigenem Unterverzeichnis ist
    /// derselbe Aufruf harmlos und trifft genau diesen einen Test.
    fn tmp_pfad(name: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU32, Ordering};
        static ZAEHLER: AtomicU32 = AtomicU32::new(0);
        let n = ZAEHLER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "agentkit_upgrade_test_{}_{}",
            std::process::id(),
            n
        ));
        std::fs::create_dir_all(&dir).expect("Test-Verzeichnis nicht anlegbar");
        dir.join(name)
    }

    #[test]
    fn ersetze_binary_tauscht_den_inhalt_aus() {
        let ziel = tmp_pfad("ziel.bin");
        // Neben `ziel`, nicht über einen zweiten `tmp_pfad`-Aufruf: der läge in
        // einem anderen Verzeichnis, und `ersetze_binary` setzt beide Dateien
        // im selben voraus (daher kommt die Atomarität des letzten `rename`).
        let tmp = ziel.with_file_name("neu.bin");
        std::fs::write(&ziel, b"alter inhalt").unwrap();
        std::fs::write(&tmp, b"neuer inhalt").unwrap();

        ersetze_binary(&ziel, &tmp).expect("Ersetzen darf nicht fehlschlagen");

        assert_eq!(std::fs::read(&ziel).unwrap(), b"neuer inhalt");
        assert!(!tmp.exists());

        std::fs::remove_dir_all(ziel.parent().unwrap()).ok();
    }

    // --------------------------------------------------------- fuehre_upgrade_aus

    /// Testdouble für [`Netz`]: liefert feste Antworten, berührt kein Netz.
    struct FakeNetz {
        text: String,
        bytes: Vec<u8>,
    }

    impl Netz for FakeNetz {
        fn text(&self, _url: &str) -> Result<String, String> {
            Ok(self.text.clone())
        }
        fn bytes(&self, _url: &str) -> Result<Vec<u8>, String> {
            Ok(self.bytes.clone())
        }
    }

    /// Eine Antwort, die keine lauffähige Binary ist, muss die `--version`-
    /// Verifikation scheitern lassen — die laufende (hier: simulierte) Binary
    /// bleibt dabei unangetastet.
    #[test]
    fn fuehre_upgrade_aus_laesst_ziel_bei_fehlgeschlagener_verifikation_unangetastet() {
        let ziel = tmp_pfad("laufende.bin");
        std::fs::write(&ziel, b"unveraendert").unwrap();

        let netz = FakeNetz {
            text: r#"{"tag_name": "v9.9.9"}"#.to_string(),
            // Groß genug für die Mindestgröße, aber keine ausführbare Datei.
            bytes: vec![0u8; 2048],
        };

        let ergebnis = fuehre_upgrade_aus(None, &netz, &ziel, false, "linux", "x86_64");

        assert!(ergebnis.is_err());
        assert_eq!(std::fs::read(&ziel).unwrap(), b"unveraendert");

        std::fs::remove_dir_all(ziel.parent().unwrap()).ok();
    }

    /// Ist die laufende Version bereits die neueste, wird gar nicht erst
    /// heruntergeladen — `FakeNetz::bytes` würde bei einem Aufruf sofort
    /// auffallen, weil sie hier absichtlich fehlerhaft wäre.
    #[test]
    fn fuehre_upgrade_aus_bricht_bei_aktueller_version_vor_dem_download_ab() {
        struct KeinDownloadNetz;
        impl Netz for KeinDownloadNetz {
            fn text(&self, _url: &str) -> Result<String, String> {
                Ok(format!(
                    r#"{{"tag_name": "v{}"}}"#,
                    env!("CARGO_PKG_VERSION")
                ))
            }
            fn bytes(&self, _url: &str) -> Result<Vec<u8>, String> {
                Err("bytes() haette hier nicht aufgerufen werden duerfen".to_string())
            }
        }
        let ziel = tmp_pfad("aktuell.bin");
        std::fs::write(&ziel, b"unveraendert").unwrap();

        let ergebnis = fuehre_upgrade_aus(None, &KeinDownloadNetz, &ziel, false, "linux", "x86_64");

        assert!(ergebnis.unwrap().contains("bereits aktuell"));
        assert_eq!(std::fs::read(&ziel).unwrap(), b"unveraendert");
        std::fs::remove_dir_all(ziel.parent().unwrap()).ok();
    }

    /// Eine unsinnige Versionsangabe muss auffallen, BEVOR das Netz befragt
    /// wird — `KeinNetz` meldet jeden Zugriff als Fehler, die erwartete
    /// Meldung ist also die der Versionsprüfung, nicht die des Netzes.
    #[test]
    fn fuehre_upgrade_aus_prueft_die_version_vor_jedem_netzaufruf() {
        struct KeinNetz;
        impl Netz for KeinNetz {
            fn text(&self, _url: &str) -> Result<String, String> {
                Err("text() haette hier nicht aufgerufen werden duerfen".to_string())
            }
            fn bytes(&self, _url: &str) -> Result<Vec<u8>, String> {
                Err("bytes() haette hier nicht aufgerufen werden duerfen".to_string())
            }
        }
        let ziel = tmp_pfad("ungueltig.bin");
        std::fs::write(&ziel, b"unveraendert").unwrap();

        let fehler = fuehre_upgrade_aus(Some("1.2"), &KeinNetz, &ziel, false, "linux", "x86_64")
            .expect_err("ungültige Version muss abgelehnt werden");

        assert!(
            fehler.contains("Ungültige Versionsangabe"),
            "unerwartete Meldung: {fehler}"
        );
        assert_eq!(std::fs::read(&ziel).unwrap(), b"unveraendert");
        std::fs::remove_dir_all(ziel.parent().unwrap()).ok();
    }

    /// Mit ausdrücklicher Zielversion steht das Ziel fest — die `latest`-
    /// Abfrage entfällt dann komplett (GitHubs unauthentifizierte API ist auf
    /// 60 Anfragen je Stunde gedeckelt). `text()` meldet hier jeden Aufruf als
    /// Fehler; dass stattdessen der Download-Pfad greift, beweist das.
    #[test]
    fn fuehre_upgrade_aus_fragt_bei_expliziter_version_nicht_nach_latest() {
        struct NurDownloadNetz;
        impl Netz for NurDownloadNetz {
            fn text(&self, _url: &str) -> Result<String, String> {
                Err("text() haette hier nicht aufgerufen werden duerfen".to_string())
            }
            fn bytes(&self, _url: &str) -> Result<Vec<u8>, String> {
                // Absichtlich unter `MIN_GROESSE` — der Lauf soll genau hier
                // enden, ohne etwas zu ersetzen.
                Ok(vec![0u8; 10])
            }
        }
        let ziel = tmp_pfad("explizit.bin");
        std::fs::write(&ziel, b"unveraendert").unwrap();

        let fehler = fuehre_upgrade_aus(
            Some("9.9.9"),
            &NurDownloadNetz,
            &ziel,
            false,
            "linux",
            "x86_64",
        )
        .expect_err("zu kleine Antwort muss abgelehnt werden");

        assert!(
            fehler.contains("verdächtig klein"),
            "unerwartete Meldung: {fehler}"
        );
        assert_eq!(std::fs::read(&ziel).unwrap(), b"unveraendert");
        std::fs::remove_dir_all(ziel.parent().unwrap()).ok();
    }

    // ------------------------------------------------------- mit_wiederholung

    /// Sofortiger Erfolg gibt das Ergebnis durch, ohne je zu warten.
    #[cfg(windows)]
    #[test]
    fn mit_wiederholung_gibt_sofortigen_erfolg_ohne_wartezeit_durch() {
        let start = std::time::Instant::now();
        let ergebnis = mit_wiederholung(|| Ok::<_, std::io::Error>(42));
        assert_eq!(ergebnis.unwrap(), 42);
        assert!(start.elapsed() < std::time::Duration::from_millis(50));
    }

    /// Ein nicht-transienter Fehler (hier: ERROR_ACCESS_DENIED, os error 5)
    /// wird sofort durchgereicht, ohne Wiederholung.
    #[cfg(windows)]
    #[test]
    fn mit_wiederholung_reicht_nicht_transienten_fehler_sofort_durch() {
        let mut calls = 0u32;
        let ergebnis = mit_wiederholung(|| {
            calls += 1;
            Err::<(), _>(std::io::Error::from_raw_os_error(5))
        });
        assert!(ergebnis.is_err());
        assert_eq!(calls, 1);
    }

    /// Ein transienter Fehler (ERROR_SHARING_VIOLATION, os error 32) wird
    /// wiederholt, bis die Closure Erfolg meldet.
    #[cfg(windows)]
    #[test]
    fn mit_wiederholung_wiederholt_bei_transienter_sperre_bis_erfolg() {
        let mut calls = 0u32;
        let ergebnis = mit_wiederholung(|| {
            calls += 1;
            if calls < 3 {
                Err(std::io::Error::from_raw_os_error(32))
            } else {
                Ok(())
            }
        });
        assert!(ergebnis.is_ok());
        assert_eq!(calls, 3);
    }

    // -------------------------------------- ist_transiente_sperre/mit_schritt

    /// `WouldBlock` gilt als transiente Sperre, `PermissionDenied` nicht —
    /// daran hängt, welcher Hinweis in [`fuehre_upgrade_aus`] erscheint.
    #[test]
    fn ist_transiente_sperre_unterscheidet_sperre_von_fehlenden_rechten() {
        let sperre = std::io::Error::new(std::io::ErrorKind::WouldBlock, "belegt");
        let rechte = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "verboten");
        assert!(ist_transiente_sperre(&sperre));
        assert!(!ist_transiente_sperre(&rechte));
    }

    /// Der rohe OS-Code einer Sperre (32/33) wird ebenfalls erkannt.
    #[cfg(windows)]
    #[test]
    fn ist_transiente_sperre_erkennt_die_rohen_os_codes() {
        assert!(ist_transiente_sperre(&std::io::Error::from_raw_os_error(
            32
        )));
        assert!(ist_transiente_sperre(&std::io::Error::from_raw_os_error(
            33
        )));
        assert!(!ist_transiente_sperre(&std::io::Error::from_raw_os_error(
            5
        )));
    }

    /// Kernpunkt: `io::Error::new` verwirft `raw_os_error()`. Ohne die
    /// Abbildung auf `WouldBlock` wäre eine angereicherte Sperre hinterher
    /// nicht mehr als solche erkennbar und der Sperr-Hinweis in
    /// [`fuehre_upgrade_aus`] toter Code.
    #[cfg(windows)]
    #[test]
    fn mit_schritt_haelt_die_sperre_ueber_das_anreichern_hinweg_erkennbar() {
        let angereichert = mit_schritt(
            std::io::Error::from_raw_os_error(32),
            "neue Binary einsetzen",
        );
        assert_eq!(angereichert.raw_os_error(), None, "Annahme der Abbildung");
        assert!(ist_transiente_sperre(&angereichert));
        assert!(
            angereichert.to_string().contains("neue Binary einsetzen"),
            "Schrittname fehlt: {angereichert}"
        );
    }

    /// Ein Rechte-Fehler behält seine Fehlerart, damit der Rechte-Hinweis
    /// weiterhin greift.
    #[cfg(windows)]
    #[test]
    fn mit_schritt_behaelt_die_fehlerart_bei_fehlenden_rechten() {
        let angereichert = mit_schritt(
            std::io::Error::from_raw_os_error(5),
            "laufende Binary beiseiteschieben",
        );
        assert_eq!(angereichert.kind(), std::io::ErrorKind::PermissionDenied);
        assert!(!ist_transiente_sperre(&angereichert));
    }

    // ------------------------------------------------ raeume_alte_tmp_dateien

    /// Trifft nur `.agentkit-upgrade-*.tmp`-Dateien, lässt andere Dateien im
    /// selben Verzeichnis (die installierte Binary, sonstige Dateien) in Ruhe.
    #[test]
    fn raeumt_alte_tmp_dateien_trifft_nur_agentkit_upgrade_tmp_dateien() {
        let dir = tmp_pfad("aufraeumen_dir");
        std::fs::create_dir_all(&dir).unwrap();
        let alte_tmp = dir.join(".agentkit-upgrade-1234.tmp");
        let andere_tmp = dir.join(".agentkit-upgrade-5678.tmp");
        let exe = dir.join("agentkit.exe");
        let sonstiges = dir.join("sonstiges.txt");
        std::fs::write(&alte_tmp, b"x").unwrap();
        std::fs::write(&andere_tmp, b"y").unwrap();
        std::fs::write(&exe, b"z").unwrap();
        std::fs::write(&sonstiges, b"w").unwrap();

        raeume_alte_tmp_dateien(&dir, std::time::Duration::ZERO);

        assert!(!alte_tmp.exists());
        assert!(!andere_tmp.exists());
        assert!(exe.exists());
        assert!(sonstiges.exists());

        std::fs::remove_dir_all(dir.parent().unwrap()).ok();
    }

    /// Die Gegenprobe zum Altersfenster: eine eben erst geschriebene tmp
    /// gehört mutmaßlich einem parallel laufenden Upgrade und muss liegen
    /// bleiben — sonst zöge ein zweiter Lauf dem ersten die Arbeitsdatei weg.
    #[test]
    fn raeumt_alte_tmp_dateien_verschont_eine_frische_tmp() {
        let dir = tmp_pfad("aufraeumen_frisch_dir");
        std::fs::create_dir_all(&dir).unwrap();
        let frisch = dir.join(".agentkit-upgrade-4711.tmp");
        std::fs::write(&frisch, b"laeuft gerade").unwrap();

        raeume_alte_tmp_dateien(&dir, TMP_LEICHE_AB);

        assert!(
            frisch.exists(),
            "frische tmp eines parallelen Laufs darf nicht gelöscht werden"
        );

        std::fs::remove_dir_all(dir.parent().unwrap()).ok();
    }

    /// `0.3.10` enthält `0.3.1` — die Verifikation muss exakt vergleichen,
    /// sonst ginge ein falsches Asset als das gewünschte durch.
    #[test]
    fn version_passt_vergleicht_exakt() {
        assert!(version_passt("agentkit 0.3.1\n", "0.3.1"));
        assert!(version_passt("agentkit 1.2.3-beta.1\r\n", "1.2.3-beta.1"));
        assert!(!version_passt("agentkit 0.3.10\n", "0.3.1"));
        assert!(!version_passt("agentkit 10.3.1\n", "0.3.1"));
        assert!(!version_passt("anderes 0.3.1\n", "0.3.1"));
    }

    /// Die neue Datei erbt die Rechte der ersetzten Binary statt fest 0755.
    #[cfg(unix)]
    #[test]
    fn uebernimm_rechte_kopiert_den_modus_der_alten_binary() {
        use std::os::unix::fs::PermissionsExt;
        let alt = tmp_pfad("rechte_alt.bin");
        let neu = alt.with_file_name("rechte_neu.bin");
        std::fs::write(&alt, b"alt").unwrap();
        std::fs::write(&neu, b"neu").unwrap();
        std::fs::set_permissions(&alt, std::fs::Permissions::from_mode(0o700)).unwrap();

        uebernimm_rechte(&alt, &neu).unwrap();

        let modus = std::fs::metadata(&neu).unwrap().permissions().mode() & 0o777;
        assert_eq!(modus, 0o700);

        std::fs::remove_dir_all(alt.parent().unwrap()).ok();
    }

    /// `upgrade_with_libc` with `musl` downloads the musl asset; without it,
    /// the glibc asset, as `fuehre_upgrade_aus` does (#292).
    #[test]
    fn upgrade_with_libc_downloads_the_asset_of_its_libc() {
        struct RecordingNet(std::cell::RefCell<Vec<String>>);
        impl Netz for RecordingNet {
            fn text(&self, url: &str) -> Result<String, String> {
                Err(format!("unexpected text() call: {url}"))
            }
            fn bytes(&self, url: &str) -> Result<Vec<u8>, String> {
                self.0.borrow_mut().push(url.to_string());
                // Below `MIN_GROESSE`: the run ends right after the download.
                Ok(vec![0u8; 10])
            }
        }
        for (musl, asset) in [
            (true, "agentkit-cli-linux-x86_64-musl"),
            (false, "agentkit-cli-linux-x86_64"),
        ] {
            let net = RecordingNet(std::cell::RefCell::new(Vec::new()));
            let target = tmp_pfad("libc.bin");
            std::fs::write(&target, b"unchanged").unwrap();
            let err =
                upgrade_with_libc(Some("9.9.9"), &net, &target, false, "linux", "x86_64", musl)
                    .expect_err("the fake download is too small");
            assert!(err.contains("verdächtig klein"), "{err}");
            assert_eq!(std::fs::read(&target).unwrap(), b"unchanged");
            std::fs::remove_dir_all(target.parent().unwrap()).ok();
            assert_eq!(
                *net.0.borrow(),
                vec![format!(
                    "https://github.com/{REPO}/releases/download/v9.9.9/{asset}"
                )],
                "musl = {musl}"
            );
        }
    }

    /// A musl build on a platform without a musl asset fails before any
    /// network call.
    #[test]
    fn upgrade_with_libc_rejects_musl_without_asset_before_the_network() {
        struct NoNet;
        impl Netz for NoNet {
            fn text(&self, url: &str) -> Result<String, String> {
                panic!("unexpected text() call: {url}")
            }
            fn bytes(&self, url: &str) -> Result<Vec<u8>, String> {
                panic!("unexpected bytes() call: {url}")
            }
        }
        let target = tmp_pfad("musl-arm.bin");
        let err = upgrade_with_libc(None, &NoNet, &target, true, "linux", "aarch64", true)
            .expect_err("no musl asset for linux/aarch64");
        assert!(err.contains("musl"), "{err}");
        std::fs::remove_dir_all(target.parent().unwrap()).ok();
    }

    /// The real adapter reports the target of a redirect and never contacts it.
    /// An error page is an answer; only a dead connection is an `Err`.
    #[cfg(feature = "upgrade")]
    #[test]
    fn redirect_is_reported_but_not_followed() {
        use std::io::{BufRead, Write};
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let other = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let target = format!("http://{}/tag/v1.2.3", other.local_addr().unwrap());
        let url = format!("http://{}/latest", server.local_addr().unwrap());
        let replies = [
            format!("HTTP/1.1 302 Found\r\nLocation: {target}\r\n"),
            "HTTP/1.1 200 OK\r\n".to_string(),
            "HTTP/1.1 404 Not Found\r\n".to_string(),
        ];
        let handle = std::thread::spawn(move || {
            for reply in replies {
                let (mut stream, _) = server.accept().unwrap();
                let mut lines = std::io::BufReader::new(stream.try_clone().unwrap()).lines();
                assert_eq!(lines.next().unwrap().unwrap(), "HEAD /latest HTTP/1.1");
                while !lines.next().unwrap().unwrap().is_empty() {}
                let end = "Content-Length: 0\r\nConnection: close\r\n\r\n";
                stream
                    .write_all(format!("{reply}{end}").as_bytes())
                    .unwrap();
            }
        });
        assert_eq!(UreqNetz.redirect(&url), Ok(Some(target)));
        assert_eq!(UreqNetz.redirect(&url), Ok(None));
        assert_eq!(UreqNetz.redirect(&url), Ok(None));
        handle.join().unwrap();
        other.set_nonblocking(true).unwrap();
        assert!(other.accept().is_err(), "the target must not be contacted");
        // The server is gone now.
        assert!(UreqNetz.redirect(&url).is_err());
    }

    // ------------------------------------------------------------ SHA256SUMS

    const ASSET: &str = "agentkit-cli-linux-x86_64";

    /// A release as the network shows it: the asset, and `SHA256SUMS` if the
    /// release has one. Records every URL so a test can prove the checksum
    /// file was asked for.
    struct ReleaseNet {
        asset: Vec<u8>,
        sums: Option<String>,
        calls: std::cell::RefCell<Vec<String>>,
    }

    impl ReleaseNet {
        fn new(sums: Option<String>) -> Self {
            ReleaseNet {
                // Above `MIN_GROESSE`, but not an executable.
                asset: vec![0u8; 2048],
                sums,
                calls: std::cell::RefCell::new(Vec::new()),
            }
        }
    }

    impl Netz for ReleaseNet {
        fn text(&self, url: &str) -> Result<String, String> {
            self.calls.borrow_mut().push(url.to_string());
            if url.ends_with("/SHA256SUMS") {
                return self.sums.clone().ok_or_else(|| "HTTP 404".to_string());
            }
            Err(format!("unexpected text() call: {url}"))
        }
        fn bytes(&self, url: &str) -> Result<Vec<u8>, String> {
            self.calls.borrow_mut().push(url.to_string());
            Ok(self.asset.clone())
        }
    }

    /// Runs an upgrade to an explicit version against `net` and returns the
    /// error plus whether the install directory still holds only the running
    /// binary, unchanged (no temporary file was left, nothing was replaced).
    fn upgrade_against(net: &ReleaseNet) -> (String, bool) {
        let target = tmp_pfad("running.bin");
        std::fs::write(&target, b"unchanged").unwrap();
        let err = fuehre_upgrade_aus(Some("9.9.9"), net, &target, false, "linux", "x86_64")
            .expect_err("the fake asset is no executable, the upgrade must fail");
        let dir = target.parent().unwrap();
        let entries = std::fs::read_dir(dir).unwrap().count();
        let untouched = entries == 1 && std::fs::read(&target).unwrap() == b"unchanged";
        std::fs::remove_dir_all(dir).ok();
        (err, untouched)
    }

    /// SHA-256 of the fake asset (2048 zero bytes), computed independently
    /// (`head -c 2048 /dev/zero | sha256sum`), not with [`sha256_hex`].
    #[cfg(feature = "upgrade")]
    const ASSET_SHA256: &str = "e5a00aa9991ac8a5ee3109844d84a55583bd20572ad3ffcd42792f3c36b183ad";
    /// SHA-256 of `abc` (FIPS 180-2 test vector): a valid hash of other bytes.
    #[cfg(feature = "upgrade")]
    const ABC_SHA256: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    #[cfg(feature = "upgrade")]
    #[test]
    fn sha256_hex_matches_known_digests() {
        assert_eq!(sha256_hex(b"abc").unwrap(), ABC_SHA256);
        assert_eq!(sha256_hex(&[0u8; 2048]).unwrap(), ASSET_SHA256);
    }

    /// A matching entry lets the upgrade go on to the `--version` check — the
    /// checksum file was fetched from the same release and passed.
    #[cfg(feature = "upgrade")]
    #[test]
    fn checksum_matches_and_upgrade_continues() {
        let hash = ASSET_SHA256;
        let net = ReleaseNet::new(Some(format!(
            "{}  agentkit-linux-x86_64\n{hash}  {ASSET}\n",
            "0".repeat(64)
        )));

        let (err, untouched) = upgrade_against(&net);

        assert!(
            err.contains("Verifikation fehlgeschlagen"),
            "expected to reach the --version check: {err}"
        );
        assert!(untouched);
        assert!(net.calls.borrow().contains(&format!(
            "https://github.com/{REPO}/releases/download/v9.9.9/SHA256SUMS"
        )));
    }

    /// A wrong hash aborts before the download is written or run.
    #[cfg(feature = "upgrade")]
    #[test]
    fn wrong_checksum_aborts_before_running() {
        let net = ReleaseNet::new(Some(format!("{ABC_SHA256} *{ASSET}\n")));

        let (err, untouched) = upgrade_against(&net);

        assert!(err.contains("Checksum mismatch"), "message: {err}");
        // The `--version` run comes only after the write; had it run, the
        // error would be the verification failure, not the mismatch.
        assert!(!err.contains("Verifikation"), "binary was run: {err}");
        assert!(untouched, "nothing may be written or replaced");
        // Nothing beyond the asset and SHA256SUMS was fetched, and SHA256SUMS
        // was the last network step: the upgrade stopped right there.
        let calls = net.calls.borrow();
        assert!(calls.last().unwrap().ends_with("/SHA256SUMS"), "{calls:?}");
    }

    /// Strict policy: a release without `SHA256SUMS` is not installed.
    #[test]
    fn missing_sha256sums_aborts() {
        let (err, untouched) = upgrade_against(&ReleaseNet::new(None));

        assert!(err.contains("Could not fetch SHA256SUMS"), "message: {err}");
        assert!(untouched);
    }

    /// `SHA256SUMS` that lists other assets only does not cover ours.
    #[test]
    fn asset_missing_from_sha256sums_aborts() {
        let net = ReleaseNet::new(Some(format!("{}  agentkit-linux-x86_64\n", "a".repeat(64))));

        let (err, untouched) = upgrade_against(&net);

        assert!(err.contains("no entry for"), "message: {err}");
        assert!(untouched);
    }

    /// An entry for our asset whose hash is not 64 hex characters aborts.
    #[test]
    fn malformed_sha256sums_entry_aborts() {
        let net = ReleaseNet::new(Some(format!("{}  {ASSET}\n", "g".repeat(64))));

        let (err, untouched) = upgrade_against(&net);

        assert!(err.contains("malformed entry"), "message: {err}");
        assert!(untouched);
    }

    /// The parser follows `sha256sum`: text and binary mode, CRLF, exact name
    /// (a longer name containing ours is not ours), first entry wins, case of
    /// the hash does not matter.
    #[test]
    fn expected_checksum_reads_sha256sum_format() {
        let a = "a".repeat(64);
        let b = "B".repeat(64);
        assert_eq!(
            expected_checksum(&format!("{a}  x\r\n"), "x"),
            Ok(a.clone())
        );
        assert_eq!(expected_checksum(&format!("{a} *x\n"), "x"), Ok(a.clone()));
        assert_eq!(
            expected_checksum(&format!("{b}  x\n{a}  x\n"), "x"),
            Ok(b.to_ascii_lowercase())
        );
        // Tab separator counts like spaces; first entry wins, so a later
        // matching entry cannot override an earlier mismatching one.
        assert_eq!(
            expected_checksum(&format!("{b}\tx\n{a}  x\n"), "x"),
            Ok(b.to_ascii_lowercase())
        );
        assert_eq!(expected_checksum(&format!("{a}\t*x\n"), "x"), Ok(a.clone()));
        assert!(expected_checksum(&format!("{a}  x.exe\n"), "x").is_err());
        assert!(expected_checksum("", "x").is_err());
    }

    /// Then the caller asks the API.
    #[cfg(feature = "upgrade")]
    #[test]
    fn a_server_without_head_does_not_answer_about_the_redirect() {
        use std::io::{BufRead, Write};
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/latest", server.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = server.accept().unwrap();
            let mut lines = std::io::BufReader::new(stream.try_clone().unwrap()).lines();
            while !lines.next().unwrap().unwrap().is_empty() {}
            let answer = "HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\n\r\n";
            stream.write_all(answer.as_bytes()).unwrap();
        });
        assert!(UreqNetz.redirect(&url).unwrap_err().contains("405"));
        handle.join().unwrap();
    }

    /// #704: like for the packages, the tag comes from the redirect of the web
    /// page. The API with its limit per IP address is not asked.
    #[test]
    fn the_latest_version_is_found_without_the_api() {
        struct Page(std::cell::RefCell<Vec<String>>);
        impl Netz for Page {
            fn text(&self, url: &str) -> Result<String, String> {
                Err(format!("HTTP 403 for {url}"))
            }
            fn bytes(&self, url: &str) -> Result<Vec<u8>, String> {
                self.0.borrow_mut().push(url.to_string());
                Err("enough".into())
            }
            fn redirect(&self, _: &str) -> Result<Option<String>, String> {
                Ok(Some(format!(
                    "https://github.com/{REPO}/releases/tag/v9.9.9"
                )))
            }
        }
        let net = Page(Default::default());
        let target = Path::new("not-written");
        let error = fuehre_upgrade_aus(None, &net, target, false, "linux", "x86_64").unwrap_err();
        assert_eq!(error, "enough");
        let asked = net.0.into_inner();
        assert_eq!(asked.len(), 1);
        assert!(asked[0].contains("/releases/download/v9.9.9/"), "{asked:?}");
    }
}
