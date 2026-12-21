# Repository-Anweisungen

## Wiki, öffentliche Dokumentation und Blog

Vor jeder Aufgabe, die das AgentKit-Wiki, die öffentliche Dokumentation unter
`website/` oder einen Blogbeitrag betrifft, lies
[`website/EDITORIAL_GUIDE.md`](website/EDITORIAL_GUIDE.md) vollständig.
Das gilt vor dem Entwerfen, Schreiben, Überarbeiten und Prüfen von Texten,
einschließlich neuer Beiträge und Änderungen an Titel, Vorschautext oder Navigation.
Wende den Leitfaden auf den betroffenen Inhalt an; ein bereits gelesener Leitfaden
muss innerhalb derselben Aufgabe nur bei Änderungen erneut gelesen werden.

Für Dateistruktur, Vorschau und Veröffentlichung lies zusätzlich
[`website/README.md`](website/README.md). Der Redaktionsleitfaden ist die zentrale
Quelle für Schreibstil und Aufbau; pflege diese Regeln dort.

## Issues

One problem per issue: one bug, one feature or one measurement, small enough to
be closed by one pull request. Several findings make several issues; link
related ones instead of collecting them. An issue that turns out to hold more
than one open point is split (one new issue per point, the old one closed with
links). Details and the project board: `CLAUDE.md`, "Conventions shared by all
crates".

## CodeGraph

Wenn am Repository-Root `.codegraph/` existiert, verwende zur Orientierung im Code
zuerst `codegraph_explore` oder `codegraph explore "<Frage oder Symbol>"`, bevor du
mit Textsuche oder Dateilesen nach Implementierungen suchst. Ohne dieses
Verzeichnis überspringe CodeGraph; eine Indexierung ist Entscheidung des Nutzers.
