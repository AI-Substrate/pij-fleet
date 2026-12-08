//! The assembled first turn (PRD 007 req-03 to req-05, blueprint 005
//! c-first-turn): the one message a seat starting in a role receives. Its
//! parts, in order: the seat's type (definition and seed, PRD 006), the role's
//! own text with its parameters filled, the parameters, what the creator added
//! (focus and packet), and the role's memory index. Each part carries the line
//! naming where it came from.
//!
//! [`assemble`] is pure. [`load`] reads the governance worktree in-process
//! (no launch). Cost: a handful of file reads per call; no loop, poll or timer.

use std::path::Path;

use serde::Serialize;
use serde_json::Value;

use super::Refusal;
use super::layout::RolePaths;
use super::{holders, memory, role, types};

/// One part of a first turn.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Part {
    /// The part's heading.
    pub heading: String,
    /// Where it came from: a governance path, a shipped path, or a seat.
    pub source: String,
    /// The text itself.
    pub text: String,
}

/// What the creator added at start (PRD 007 req-04).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Creator {
    /// The creating seat.
    pub seat: String,
    /// `--focus`: a line or two.
    pub focus: Option<String>,
    /// `--packet <file>`: the file's name as given, and its text.
    pub packet: Option<(String, String)>,
    /// A pod's subject (PRD 008 req-12): the memory part reads the role's
    /// notes for it, not the role's own.
    pub subject: Option<String>,
    /// `--fresh` (PRD 008 req-12): leave earlier memory out, and say so.
    pub fresh: bool,
}

/// Everything [`assemble`] reads, gathered by [`load`] (or a test).
#[derive(Clone, Debug, PartialEq)]
pub struct Sources {
    /// The role id.
    pub role: String,
    /// The role document.
    pub document: Value,
    /// The role document's governance path.
    pub document_path: String,
    /// The type's seed as [`types::seed`] answers it, when the role is typed.
    pub seed: Option<Value>,
    /// The standing packet's brief, `(path, text)`, when it is a brief.
    pub brief: Option<(String, String)>,
    /// The role's memory index, `(path, text)`.
    pub memory: Option<(String, String)>,
}

/// Read role `id`'s sources from the governance worktree.
///
/// # Errors
/// [`super::directory::E_ROLE_MISSING`] for a role with no readable document;
/// a brief that is not a readable file in the worktree
/// ([`super::E_BRIEF_MISSING`]); an unreadable seed.
pub fn load(worktree: &Path, id: &str, subject: Option<&str>) -> Result<Sources, Refusal> {
    let paths = RolePaths::new(id)?;
    let bytes = std::fs::read(worktree.join(&paths.document)).map_err(|_| {
        Refusal::new(
            super::directory::E_ROLE_MISSING,
            format!("role {id:?} does not exist in this project's directory"),
        )
        .with_next(format!(
            "Add it first: pij directory add {id} --type <type> --why <text> ..."
        ))
    })?;
    let document: Value = serde_json::from_slice(&bytes).map_err(|error| {
        Refusal::new(
            "E-RS-ARG",
            format!("role {id:?}'s document is not JSON: {error}"),
        )
    })?;
    super::directory::refuse_retired(id, &role::standing(&document))?;
    let seed = types::of_role(&document)
        .map(|kind| types::seed(Some(worktree), kind))
        .transpose()?;
    role::check_brief(&bytes, worktree)?;
    let brief = role_section(&document, "standing_packet")
        .filter(|packet| packet["source"] == "brief")
        .and_then(|packet| packet["brief"].as_str())
        .and_then(|path| {
            std::fs::read_to_string(worktree.join(path))
                .ok()
                .map(|text| (path.to_string(), text))
        });
    let memory = memory::read_index(worktree, id, subject)
        .ok()
        .and_then(|index| {
            Some((
                index["path"].as_str()?.to_string(),
                index["index"].as_str()?.to_string(),
            ))
        });
    Ok(Sources {
        role: id.to_string(),
        document,
        document_path: paths.document.display().to_string(),
        seed,
        brief,
        memory,
    })
}

/// What starting a seat in a role needs, read before any launch.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Start {
    /// The whole first turn.
    pub first_turn: String,
    /// Its parts, in order.
    pub parts: Vec<Part>,
    /// The role's launch settings (`default_seat`: harness, model, effort),
    /// `{}` when it names none (PRD 007 req-06).
    pub default_seat: Value,
    /// Things to say that start nothing: a type with no governance seed.
    pub warnings: Vec<String>,
    /// The role's type, when it names one.
    pub role_type: Option<String>,
}

/// Role `id`'s first turn as a seat starting in it would get it: [`load`],
/// then the `--set` values checked against the role's parameters
/// ([`role::fill_parameters`]), then [`assemble`]; with the role's launch
/// settings and what to warn. Writes nothing.
///
/// # Errors
/// What [`load`] and [`role::fill_parameters`] refuse; `E-RS-ARG` for an
/// instance key outside the name grammar.
pub fn start(
    worktree: &Path,
    id: &str,
    instance: &str,
    sets: &[(String, String)],
    creator: &Creator,
) -> Result<Start, Refusal> {
    if !instance.is_empty() {
        super::layout::check_instance(instance)?;
    }
    refuse_secrets(sets, creator)?;
    if let Some(subject) = &creator.subject {
        memory::check_subject(subject)?;
    }
    let sources = load(worktree, id, creator.subject.as_deref())?;
    let filled = role::fill_parameters(id, &sources.document, sets)?;
    let (first_turn, parts) = assemble(&sources, instance, &filled, creator);
    let warnings = sources
        .seed
        .iter()
        .filter(|seed| seed["source"] == "shipped")
        .map(|seed| {
            let kind = seed["type"].as_str().unwrap_or_default();
            format!(
                "this repo has no seed for {kind} at {}, so pij used the one it ships; to keep that one here: pij directory seed {kind} --shipped --why <text>",
                types::seed_path(kind).display()
            )
        })
        .collect();
    Ok(Start {
        first_turn,
        parts,
        default_seat: role_section(&sources.document, "default_seat")
            .cloned()
            .unwrap_or_else(|| serde_json::json!({})),
        warnings,
        role_type: types::of_role(&sources.document).map(str::to_string),
    })
}

fn role_section<'a>(document: &'a Value, name: &str) -> Option<&'a Value> {
    document["sections"]
        .as_array()?
        .iter()
        .find(|section| section["name"] == name)
        .map(|section| &section["value"])
}

fn strings(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// A creator's text that looks like a secret (review of #345, N5).
pub const E_SECRET: &str = "E-RS-FIRST-TURN-SECRET";

/// Which rule a secret-looking line tripped: named in the refusal so the
/// caller can find it without the text being repeated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SecretKind {
    /// A name holding KEY, TOKEN, SECRET or PASSWORD given a value.
    Assigned,
    /// A long run of key characters.
    Run,
}

impl SecretKind {
    fn describe(self) -> &'static str {
        match self {
            Self::Assigned => {
                "a name holding KEY, TOKEN, SECRET or PASSWORD followed by = or : and a value of 8 or more characters"
            }
            Self::Run => {
                "a run of 32 or more characters (letters, digits, + / _ -) mixing upper case, lower case and digits"
            }
        }
    }
}

/// Where in a text a secret-looking value sits: its 1-based line, and the
/// rule it tripped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SecretHit {
    /// 1-based line within the text scanned.
    pub line: usize,
    /// The rule it tripped.
    pub kind: SecretKind,
}

/// The 1-based line of `text` that looks like a secret: a name holding KEY,
/// TOKEN, SECRET or PASSWORD followed by `=` or `:` and a value of eight or
/// more characters, or a run of 32 or more key characters mixing upper case,
/// lower case and digits. A seat id, a commit hash or a UUID has no upper
/// case, so it never matches.
pub fn secret_line(text: &str) -> Option<usize> {
    secret_hit(text).map(|hit| hit.line)
}

/// [`secret_line`], with the rule the line tripped.
pub fn secret_hit(text: &str) -> Option<SecretHit> {
    const NAMES: [&str; 4] = ["KEY", "TOKEN", "SECRET", "PASSWORD"];
    let assigned = |line: &str| {
        let upper = line.to_ascii_uppercase();
        NAMES.iter().any(|name| {
            upper.match_indices(name).any(|(at, _)| {
                let rest = upper[at + name.len()..]
                    .trim_start_matches(|ch: char| ch.is_ascii_alphanumeric() || ch == '_')
                    .trim_start();
                let Some(value) = rest.strip_prefix(['=', ':']) else {
                    return false;
                };
                let value: String = value
                    .trim_start()
                    .trim_start_matches(['"', '\''])
                    .chars()
                    .take_while(|ch| !ch.is_whitespace() && !matches!(ch, '"' | '\''))
                    .collect();
                value.chars().count() >= 8 && !value.starts_with('<')
            })
        })
    };
    let keyish = |word: &str| {
        word.len() >= 32
            && word.chars().any(|ch| ch.is_ascii_uppercase())
            && word.chars().any(|ch| ch.is_ascii_lowercase())
            && word.chars().any(|ch| ch.is_ascii_digit())
    };
    // The run counts `/` as a key character (base64 uses it), so a whole
    // absolute path with one capital letter would read as a secret. A word
    // that starts with `/` (an absolute or `~/` path) is checked one segment
    // at a time, as #346 does for a `--set` value. A BRAKE narrowed: a key
    // still trips when any 32-character run between slashes looks like one.
    let run = |line: &str| {
        line.split(|ch: char| !(ch.is_ascii_alphanumeric() || matches!(ch, '+' | '/' | '_' | '-')))
            .any(|word| {
                if word.starts_with('/') {
                    word.split('/').any(keyish)
                } else {
                    keyish(word)
                }
            })
    };
    text.lines().enumerate().find_map(|(index, line)| {
        let kind = if assigned(line) {
            SecretKind::Assigned
        } else if run(line) {
            SecretKind::Run
        } else {
            return None;
        };
        Some(SecretHit {
            line: index + 1,
            kind,
        })
    })
}

/// Whether one `--set` value looks like a secret. The long-run check counts
/// `/` as a key character, so a whole absolute path with one capital letter
/// would read as a secret: a path is checked one segment at a time (#346
/// review, B346-R1-01).
pub fn secret_value(value: &str) -> bool {
    secret_in_value(value).is_some()
}

/// Where in one `--set` value a secret-looking run sits (`line N`, or `path
/// segment N` for a path value) and the rule it tripped; never the text.
pub fn secret_in_value(value: &str) -> Option<(String, SecretKind)> {
    if value.starts_with('/') || value.starts_with("~/") {
        value
            .split('/')
            .filter(|segment| !segment.is_empty())
            .enumerate()
            .find_map(|(index, segment)| {
                secret_hit(segment).map(|hit| (format!("path segment {}", index + 1), hit.kind))
            })
    } else {
        secret_hit(value).map(|hit| (format!("line {}", hit.line), hit.kind))
    }
}

/// Refuse a first turn whose creator text looks like a secret: the parts
/// the creator adds (`--set` values, `--focus`, `--packet`) are committed to
/// the governance branch, which may be public. A BRAKE: it only ever commits
/// less. The refusal names the part, the line WITHIN that part and the rule
/// it tripped, never the text.
fn refuse_secrets(sets: &[(String, String)], creator: &Creator) -> Result<(), Refusal> {
    let next = "Take the secret out and point the seat at where it lives instead; if it is not a secret, reword that line so it no longer matches";
    if let Some((name, (place, kind))) = sets
        .iter()
        .find_map(|(name, value)| secret_in_value(value).map(|found| (name, found)))
    {
        return Err(Refusal::new(
            E_SECRET,
            format!(
                "part: parameter {name} (--set {name}), {place} of that value, looks like a secret: {}; the first turn is committed to the governance branch",
                kind.describe()
            ),
        )
        .with_next(next));
    }
    let mut parts: Vec<(String, &str)> = Vec::new();
    if let Some(focus) = &creator.focus {
        parts.push(("focus (--focus)".to_string(), focus));
    }
    if let Some((file, text)) = &creator.packet {
        parts.push((format!("packet {file} (--packet)"), text));
    }
    for (part, text) in parts {
        if let Some(hit) = secret_hit(text) {
            return Err(Refusal::new(
                E_SECRET,
                format!(
                    "part: {part}, line {} of that part (not of the whole first turn), looks like a secret: {}; the first turn is committed to the governance branch",
                    hit.line,
                    hit.kind.describe()
                ),
            )
            .with_next(next));
        }
    }
    Ok(())
}

/// `text` with each filled parameter's `<name>` placeholder replaced.
pub fn fill(text: &str, filled: &[(String, String)]) -> String {
    filled.iter().fold(text.to_string(), |text, (name, value)| {
        text.replace(&format!("<{name}>"), value)
    })
}

fn bullets(title: &str, items: &[String], filled: &[(String, String)]) -> String {
    if items.is_empty() {
        return String::new();
    }
    let mut out = format!("\n{title}:\n");
    for item in items {
        out.push_str(&format!("- {}\n", fill(item, filled)));
    }
    out
}

/// The first turn for a seat starting in `sources.role` (instance
/// `instance`, empty for none), with `filled` parameters and what `creator`
/// added: the whole text, and its parts.
pub fn assemble(
    sources: &Sources,
    instance: &str,
    filled: &[(String, String)],
    creator: &Creator,
) -> (String, Vec<Part>) {
    let document = &sources.document;
    let meta = role_section(document, "meta")
        .cloned()
        .unwrap_or(Value::Null);
    let mut parts = Vec::new();

    match types::of_role(document).and_then(|kind| types::get(kind).ok()) {
        Some(def) => {
            let shown = def.show();
            // PRD 009 req-06: the type's purpose, lifecycle, keeps and rules
            // are its `pij docs` page; the first turn names it and carries only
            // what the page cannot: the role's own changes to those rules.
            // Authority is the seat role assign stamps (ruling C1): from the
            // type, which only project-manager and pa carry (PRD 006 req-05).
            let position = holders::seat_role_for(&sources.role, Some(&def.id));
            let mut text = format!(
                "You are a {} seat ({}): {}\nCarries authority: {}, as your role's type makes you a {position}.\nYour type in full: pij docs get {}\n",
                def.id,
                shown["title"].as_str().unwrap_or(&def.id),
                def.line(),
                if position == "worker" { "no" } else { "yes" },
                types::docs_page(&def.id),
            );
            let changes: Vec<String> = def
                .rules
                .iter()
                .filter_map(|rule| {
                    changed(document, &rule.id)
                        .map(|why| format!("- {} ({}): {why}\n", rule.text, rule.id))
                })
                .collect();
            if !changes.is_empty() {
                text.push_str("\nYour role changes these rules of your type:\n");
                text.push_str(&changes.concat());
            }
            if let Some(seed) = &sources.seed {
                text.push('\n');
                text.push_str(seed["text"].as_str().unwrap_or_default().trim_end());
                text.push('\n');
            }
            let seed_source = sources
                .seed
                .as_ref()
                .map(|seed| {
                    format!(
                        "; seed {} ({})",
                        seed["path"].as_str().unwrap_or("?"),
                        seed["source"].as_str().unwrap_or("?")
                    )
                })
                .unwrap_or_default();
            parts.push(Part {
                heading: format!("Your seat type: {}", def.id),
                source: format!("{} (shipped v{}){seed_source}", shown["path"].as_str().unwrap_or("?"), def.version),
                text,
            });
        }
        None => parts.push(Part {
            heading: "Your seat type: none recorded".to_string(),
            source: sources.document_path.clone(),
            text: format!(
                "Role {} was written before seat types and names none. The prime gives it one with `pij directory retype` or `pij directory edit {} --set type=<type>`.\n",
                sources.role, sources.role
            ),
        }),
    }

    let address = if instance.is_empty() {
        sources.role.clone()
    } else {
        format!("{}/{instance}", sources.role)
    };
    let mut text = format!(
        "You hold role {address}: {}.\n",
        meta["title"].as_str().unwrap_or(&sources.role)
    );
    if let Some(summary) = meta["summary"].as_str() {
        text.push_str(&format!("\n{}\n", fill(summary, filled)));
    }
    let scope = role_section(document, "scope");
    text.push_str(&bullets(
        "Rules",
        &strings(scope.map(|scope| &scope["rules"])),
        filled,
    ));
    text.push_str(&bullets(
        "Paths you own",
        &strings(scope.map(|scope| &scope["paths"])),
        filled,
    ));
    text.push_str(&bullets(
        "Out of scope",
        &strings(role_section(document, "out_of_scope")),
        filled,
    ));
    text.push_str(&bullets(
        "Never touch",
        &strings(role_section(document, "forbidden_paths")),
        filled,
    ));
    let mut source = sources.document_path.clone();
    match (&sources.brief, role_section(document, "standing_packet")) {
        (Some((path, brief)), _) => {
            text.push_str(&format!("\n{}\n", fill(brief, filled).trim_end()));
            source.push_str(&format!("; brief {path}"));
        }
        (None, Some(packet)) => {
            if let Some(inline) = packet["text"].as_str() {
                text.push_str(&format!("\n{}\n", fill(inline, filled).trim_end()));
            }
        }
        (None, None) => {}
    }
    parts.push(Part {
        heading: format!("Your role: {address}"),
        source,
        text,
    });

    if !filled.is_empty() {
        parts.push(Part {
            heading: "Parameters".to_string(),
            source: format!("set at start by {}", creator.seat),
            text: filled
                .iter()
                .map(|(name, value)| format!("- {name} = {value}\n"))
                .collect(),
        });
    }
    if let Some(focus) = &creator.focus {
        parts.push(Part {
            heading: format!("Focus from {}", creator.seat),
            source: format!("--focus by {}", creator.seat),
            text: format!("{}\n", focus.trim_end()),
        });
    }
    if let Some((file, packet)) = &creator.packet {
        parts.push(Part {
            heading: format!("Packet from {}", creator.seat),
            source: format!("--packet {file} by {}", creator.seat),
            text: format!("{}\n", packet.trim_end()),
        });
    }
    let about = creator
        .subject
        .as_deref()
        .map(|subject| format!(" about {subject}"))
        .unwrap_or_default();
    let subject_flag = creator
        .subject
        .as_deref()
        .map(|subject| format!(" --subject {subject}"))
        .unwrap_or_default();
    if creator.fresh {
        parts.push(Part {
            heading: format!("What role {} remembers{about}", sources.role),
            source: format!("--fresh by {}", creator.seat),
            text: format!(
                "This seat starts fresh: earlier notes are left out on purpose. Write what you learn with `pij directory memory add {}{subject_flag} ...`.\n",
                sources.role
            ),
        });
    } else if let Some((path, index)) = &sources.memory {
        parts.push(Part {
            heading: format!("What role {} remembers{about}", sources.role),
            source: path.clone(),
            text: format!(
                "{}\n\nRead a note with `pij directory memory {}{subject_flag} --note <slug>`; write one with `pij directory memory add {}{subject_flag} ...`.\n",
                index.trim_end(),
                sources.role,
                sources.role
            ),
        });
    }

    let mut whole = format!("# First turn: role {address}\n");
    for part in &parts {
        whole.push_str(&format!(
            "\n## {}\nsource: {}\n\n{}",
            part.heading, part.source, part.text
        ));
    }
    (whole, parts)
}

fn changed<'a>(document: &'a Value, rule: &str) -> Option<&'a str> {
    role_section(document, "type_changes")?
        .as_array()?
        .iter()
        .find(|row| row["rule"] == rule)?["why"]
        .as_str()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn sources(document: Value) -> Sources {
        Sources {
            role: "notes".into(),
            seed: types::of_role(&document).map(|kind| types::seed(None, kind).unwrap()),
            document,
            document_path: ".harness/government/community/roles/notes/role.dd.json".into(),
            brief: None,
            memory: Some((
                ".harness/government/community/roles/notes/memory/INDEX.md".into(),
                "# notes memory\n- [first call](2026-11-01-first.dd.md)\n".into(),
            )),
        }
    }

    fn document() -> Value {
        json!({"sections": [
            {"name": "meta", "value": {"id": "notes", "title": "Note taker", "type": "reviewer",
                "summary": "Takes notes for <subject>."}},
            {"name": "scope", "value": {"paths": [], "rules": ["Write one note per <subject> call."]}},
            {"name": "type_changes", "value": [{"rule": "compact-after-job", "why": "keeps the call's context"}]},
            {"name": "standing_packet", "value": {"source": "inline", "text": "Publish to <session>."}},
        ]})
    }

    #[test]
    fn the_first_turn_is_type_role_parameters_creator_then_memory_each_with_its_source() {
        let filled = vec![
            ("subject".to_string(), "acme".to_string()),
            ("session".to_string(), "/tmp/s1".to_string()),
        ];
        let creator = Creator {
            seat: "pij-brisk-marten".into(),
            focus: Some("Start with the agenda.".into()),
            packet: Some(("packet.md".into(), "Bring last week's actions.".into())),
            ..Creator::default()
        };
        let (text, parts) = assemble(&sources(document()), "", &filled, &creator);
        let headings: Vec<&str> = parts.iter().map(|part| part.heading.as_str()).collect();
        assert_eq!(
            headings,
            [
                "Your seat type: reviewer",
                "Your role: notes",
                "Parameters",
                "Focus from pij-brisk-marten",
                "Packet from pij-brisk-marten",
                "What role notes remembers",
            ]
        );
        assert!(
            parts[0]
                .source
                .contains("templates/types/reviewer/v1/type.dd.json")
        );
        assert!(
            parts[0]
                .source
                .contains("seed templates/types/reviewer/v1/seed.md (shipped)")
        );
        assert!(
            parts[0].text.contains(
                "Your role changes these rules of your type:\n- Is compacted after every job, after writing its memory note. (compact-after-job): keeps the call's context\n"
            ),
            "{}",
            parts[0].text
        );
        assert!(
            parts[1].text.contains("Takes notes for acme."),
            "{}",
            parts[1].text
        );
        assert!(parts[1].text.contains("Write one note per acme call."));
        assert!(parts[1].text.contains("Publish to /tmp/s1."));
        assert_eq!(parts[3].source, "--focus by pij-brisk-marten");
        assert!(text.starts_with("# First turn: role notes\n"));
        assert_eq!(text.matches("\nsource: ").count(), parts.len());
    }

    /// PRD 009 req-06: the type part names the type's `pij docs` page instead
    /// of carrying its definition, and keeps only the role's own rule changes.
    #[test]
    fn the_type_part_names_its_page_and_carries_only_the_roles_rule_changes() {
        let mut knowledge = document();
        knowledge["sections"][0]["value"]["type"] = json!("knowledge");
        knowledge["sections"][0]["value"]["keeps"] = json!("notes/area.md");
        knowledge["sections"][2]["value"] = json!([]);
        let (_, parts) = assemble(&sources(knowledge), "", &[], &Creator::default());
        let text = &parts[0].text;
        let def = types::get("knowledge").unwrap();
        assert!(
            text.starts_with(&format!(
                "You are a knowledge seat (Knowledge): {}\nCarries authority: no, as your role's type makes you a worker.\nYour type in full: pij docs get types/knowledge\n",
                def.line()
            )),
            "{text}"
        );
        for rule in &def.rules {
            assert!(!text.contains(&rule.text), "the page holds {}", rule.id);
        }
        assert!(!text.contains("Your role changes"), "no changes, no list");
        assert!(text.contains(def.seed.trim_end()), "the seed stays");
        let (_, reviewer) = assemble(&sources(document()), "", &[], &Creator::default());
        let independent = &types::get("reviewer").unwrap().rules[0];
        assert_eq!(independent.id, "independent");
        assert!(
            !reviewer[0].text.contains(&independent.text),
            "{}",
            reviewer[0].text
        );
        assert!(
            reviewer[0]
                .text
                .contains("(compact-after-job): keeps the call's context")
        );
        // Review of #351, B351-R1-01: the first turn says what assign stamps
        // (ruling C1), and for a typed role that is its type, not its id.
        let authority = |role: &str, kind: &str| {
            let mut document = document();
            document["sections"][0]["value"]["type"] = json!(kind);
            document["sections"][2]["value"] = json!([]);
            let mut sources = sources(document);
            sources.role = role.to_string();
            let (_, parts) = assemble(&sources, "", &[], &Creator::default());
            parts[0]
                .text
                .lines()
                .find(|line| line.starts_with("Carries authority"))
                .unwrap()
                .to_string()
        };
        assert_eq!(
            authority("release-helper", "pa"),
            "Carries authority: yes, as your role's type makes you a pa."
        );
        assert_eq!(
            authority("pa", "worker"),
            "Carries authority: no, as your role's type makes you a worker."
        );
        assert_eq!(
            authority("team-pm", "project-manager"),
            "Carries authority: yes, as your role's type makes you a pm."
        );
        assert!(authority("pm-2", "coder").starts_with("Carries authority: no"));
    }

    /// PRD 008 req-12: `--fresh` leaves the memory index out and says so; a
    /// subject's turn tells the seat to file its notes under that subject.
    #[test]
    fn a_fresh_first_turn_leaves_memory_out_and_a_subject_is_named() {
        let fresh = Creator {
            seat: "pij-a".into(),
            subject: Some("acme".into()),
            fresh: true,
            ..Creator::default()
        };
        let (text, parts) = assemble(&sources(document()), "", &[], &fresh);
        let memory = parts.last().unwrap();
        assert_eq!(memory.heading, "What role notes remembers about acme");
        assert!(memory.text.contains("starts fresh"), "{}", memory.text);
        assert!(memory.text.contains("--subject acme"), "{}", memory.text);
        assert!(!text.contains("first call"), "no earlier note: {text}");
        let kept = Creator {
            subject: Some("acme".into()),
            ..Creator::default()
        };
        let (text, _) = assemble(&sources(document()), "", &[], &kept);
        assert!(
            text.contains("first call") && text.contains("--subject acme --note"),
            "{text}"
        );
    }

    #[test]
    fn a_secret_looking_line_is_found_and_ordinary_text_is_not() {
        assert_eq!(secret_line("first\napi_key = sk-live-abcdef123"), Some(2));
        assert_eq!(secret_line("PASSWORD: hunter2hunter2"), Some(1));
        assert_eq!(secret_line("token=\"abcdefgh\""), Some(1));
        assert_eq!(
            secret_line("x AKIAIOSFODNN7EXAMPLEkeyMaterial1234 y"),
            Some(1)
        );
        for clean in [
            "Review the key decisions: there are three.",
            "token: <token>",
            "commit 49ef44281f92522ffabd4d3ca6e1fa4e75d09ef3, seat pij-multiple-nightingale",
            "session 7c8a587b-d7e7-4cef-ac26-b7dfd31eb0e0",
            "Never read credential files or commit secrets.",
        ] {
            assert_eq!(secret_line(clean), None, "{clean}");
        }
        let creator = Creator {
            seat: "pij-a".into(),
            focus: Some("ok\nSECRET=abcdefgh12".into()),
            ..Creator::default()
        };
        let refused = refuse_secrets(&[], &creator).unwrap_err();
        assert_eq!(refused.code, E_SECRET);
        assert!(
            refused
                .message
                .starts_with("part: focus (--focus), line 2 of that part"),
            "{refused}"
        );
        assert!(!refused.message.contains("abcdefgh12"), "never echoes it");
    }

    /// Report of #345: a packet's refusal names the part, the line within it
    /// and the rule tripped, never the text; a parameter names itself.
    #[test]
    fn a_secret_refusal_names_the_part_its_line_and_the_rule() {
        let key = format!("aB3{}", "xY7".repeat(11));
        let creator = Creator {
            seat: "pij-a".into(),
            packet: Some(("notes.md".into(), format!("# Notes\n\nsee {key} here\n"))),
            ..Creator::default()
        };
        let refused = refuse_secrets(&[], &creator).unwrap_err();
        assert!(
            refused.message.starts_with(
                "part: packet notes.md (--packet), line 3 of that part (not of the whole first turn), looks like a secret: a run of 32"
            ),
            "{refused}"
        );
        assert!(!refused.message.contains(&key), "never echoes it");
        let assigned = Creator {
            seat: "pij-a".into(),
            packet: Some(("p.md".into(), "x\npassword: abcdefgh12".into())),
            ..Creator::default()
        };
        let refused = refuse_secrets(&[], &assigned).unwrap_err();
        assert!(
            refused.message.contains("line 2 of that part")
                && refused.message.contains("a name holding KEY"),
            "{refused}"
        );
        let refused =
            refuse_secrets(&[("token".into(), key.clone())], &Creator::default()).unwrap_err();
        assert!(
            refused
                .message
                .starts_with("part: parameter token (--set token), line 1 of that value"),
            "{refused}"
        );
        // B360-R1-02: a multiline value names the line within it and the rule.
        let refused = refuse_secrets(
            &[("brief".into(), format!("first line\n{key}"))],
            &Creator::default(),
        )
        .unwrap_err();
        assert!(
            refused.message.starts_with(
                "part: parameter brief (--set brief), line 2 of that value, looks like a secret: a run of 32"
            ),
            "{refused}"
        );
        assert!(!refused.message.contains(&key), "never echoes it");
        let refused = refuse_secrets(
            &[("dir".into(), format!("/Work/{key}/x"))],
            &Creator::default(),
        )
        .unwrap_err();
        assert!(
            refused.message.contains("path segment 2 of that value"),
            "{refused}"
        );
    }

    /// Report of #345: an absolute path in a packet or focus (capitals and
    /// digits, 32+ characters with its slashes) and a GitHub noreply address
    /// are not secrets. The brake still catches real-shaped keys: a bare
    /// token, a base64 key with slashes, and a key held in one path segment.
    /// Every key here is a generated dummy.
    #[test]
    fn paths_and_noreply_addresses_pass_and_key_shapes_still_refuse() {
        for clean in [
            "- Fresh clone at /Users/Someone/Work/team-work/rules-s1, on a branch off main",
            "see ~/Work/Projects/Unimatrix2/main/docs/plans/042-rules/plan.md",
            "Co-authored-by: Bot <198982749+Copilot@users.noreply.github.com>",
            "email 41898282+github-actions[bot]@users.noreply.github.com",
        ] {
            assert_eq!(secret_line(clean), None, "{clean}");
        }
        let token = format!("ghp_{}", "Ab1".repeat(12));
        let base64 = format!(
            "{}/{}/{}",
            "wJa1rX".repeat(2),
            "K7mDe".repeat(2),
            "bP9xR".repeat(3)
        );
        let segment = format!("/tmp/{}/x", "aB3dE5fG".repeat(5));
        for (name, secret) in [("token", token), ("base64", base64), ("segment", segment)] {
            assert_eq!(
                secret_hit(&format!("ok\n{secret}")),
                Some(SecretHit {
                    line: 2,
                    kind: SecretKind::Run
                }),
                "{name}"
            );
        }
    }

    /// #346 review B346-R1-01: a `--set` path with capital letters is not a
    /// secret; a secret held in one of its segments still is.
    #[test]
    fn a_path_value_is_checked_one_segment_at_a_time() {
        assert!(!secret_value("/Users/Someone/Work/pij-laneA/T/pij-run-123"));
        assert!(secret_value("/tmp/aB3dE5fG7hJ9kL1mN3pQ5rS7tU9vW1xY3zA"));
        assert!(secret_value("API_TOKEN=abcd1234EFGH5678"));
        let creator = Creator {
            seat: "pij-a".into(),
            ..Creator::default()
        };
        assert!(refuse_secrets(&[("work-folder".into(), "/Users/A/B".into())], &creator).is_ok());
    }

    #[test]
    fn a_role_from_before_types_still_assembles_and_says_how_to_type_it() {
        let mut untyped = document();
        untyped["sections"][0]["value"]
            .as_object_mut()
            .unwrap()
            .remove("type");
        let (_, parts) = assemble(&sources(untyped), "42", &[], &Creator::default());
        assert_eq!(parts[0].heading, "Your seat type: none recorded");
        assert!(parts[0].text.contains("pij directory retype"));
        assert_eq!(parts[1].heading, "Your role: notes/42");
        assert!(
            parts[1].text.contains("<subject>"),
            "an unfilled placeholder stays"
        );
    }
}
