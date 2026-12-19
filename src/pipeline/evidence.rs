use super::{analyze_diff, plan::TargetOptions};
use crate::git;
use crate::kagami::{KagamiDiffScope, KagamiPreflight, UnchangedDeadOutcome};
use crate::types::{StageDiagnostic, TargetInfo};
use anyhow::Result;
use kagami::graph::dead::DeadSymbol;
use serde::Serialize;
use std::fmt::Write;
use std::path::PathBuf;

#[derive(Serialize)]
pub struct Evidence {
    target: TargetInfo,
    files_changed: usize,
    #[serde(flatten)]
    preflight: KagamiPreflight,
}

impl Evidence {
    pub fn build(opts: TargetOptions, scip_files: &[PathBuf]) -> Result<Self> {
        let (target, config) = opts.resolve()?;
        let files = git::changed_files(&opts.repo, &target.base_sha, &target.head_sha)?;
        let preflight = if files.is_empty() {
            let reason = "no changed files";
            KagamiPreflight::empty(StageDiagnostic::new("kagami", "skipped", reason), reason)
        } else {
            let diffs = git::diff_by_file(&opts.repo, &target.base_sha, &target.head_sha)?;
            let generated = files
                .iter()
                .filter(|file| {
                    git::is_generated_or_artifact(&file.path, &config.diff.exclude_globs)
                })
                .map(|file| file.path.clone())
                .collect();
            let scope = KagamiDiffScope::from_changed_files(&files, &generated).with_diffs(&diffs);
            analyze_diff(
                &opts.repo,
                &target,
                &scope,
                &config.kagami,
                scip_files,
                None,
            )
            .1
        };
        Ok(Self {
            target,
            files_changed: files.len(),
            preflight,
        })
    }

    pub fn failed(&self) -> bool {
        self.preflight.diagnostic.status == "error"
    }

    pub fn markdown(&self) -> String {
        let p = &self.preflight;
        let t = &self.target;
        let mut out = format!(
            "# Kantei evidence\n\n**Kagami {}** · {} changed {}\n\n    Repository {}\n    Base {} ({})\n    Head {} ({})\n    {}\n",
            p.diagnostic.status,
            self.files_changed,
            if self.files_changed == 1 {
                "file"
            } else {
                "files"
            },
            t.repo.escape_debug(),
            t.base_ref.escape_debug(),
            t.base_sha,
            t.head_ref.escape_debug(),
            t.head_sha,
            p.diagnostic.message.escape_debug(),
        );
        if self.files_changed == 0 {
            return out;
        }
        if self.failed() {
            out.push_str("\nAnalysis incomplete. Available results follow.\n");
        }
        if let Some(d) = &p.dead {
            section(
                &mut out,
                "Newly dead in changed files",
                d.report.total_dead,
                d.truncated,
            );
            for symbol in &d.report.symbols {
                write_symbol(&mut out, symbol);
            }
        }
        let title = "Newly dead in unchanged files";
        match &p.unchanged_dead {
            UnchangedDeadOutcome::Report(r) => {
                section(&mut out, title, r.total_unchanged_dead, r.truncated);
                for row in &r.symbols {
                    write_symbol(&mut out, &row.dead);
                    for c in &row.former_callers_in_diff {
                        write!(out, "      Former caller at base {}:{}  {}", c.file.escape_debug(), c.base_line, c.symbol.escape_debug()).unwrap();
                        if let Some(via) = &c.via {
                            write!(out, " via {}", via.escape_debug()).unwrap();
                        }
                        out.push('\n');
                    }
                }
            }
            UnchangedDeadOutcome::Empty => section(&mut out, title, 0, false),
            UnchangedDeadOutcome::Skipped { reason } => writeln!(out, "\n## {title}\n\nSkipped · {reason}").unwrap(),
            UnchangedDeadOutcome::Suppressed { raw_count } => writeln!(out, "\n## {title}\n\nSuppressed · {raw_count} candidates exceeded the attribution limit.").unwrap(),
            UnchangedDeadOutcome::Error => writeln!(out, "\n## {title}\n\nAnalysis failed.").unwrap(),
        }
        if let Some(s) = &p.similar {
            section(
                &mut out,
                "Head similarity touching changed lines",
                s.total_pairs,
                s.truncated,
            );
            if !s.pairs.is_empty() {
                out.push_str("Pairs may predate this diff.\n\n");
            }
            for pair in &s.pairs {
                writeln!(
                    out,
                    "    {:.3}  {}:{}-{}  {}\n           {}:{}-{}  {}",
                    pair.score,
                    pair.file_a.escape_debug(),
                    pair.span_a.start_line,
                    pair.span_a.end_line,
                    pair.symbol_a.escape_debug(),
                    pair.file_b.escape_debug(),
                    pair.span_b.start_line,
                    pair.span_b.end_line,
                    pair.symbol_b.escape_debug()
                )
                .unwrap();
            }
        }
        if let Some(d) = &p.doc_diagnostics {
            section(
                &mut out,
                "New document diagnostics",
                d.report.total_dead,
                d.truncated,
            );
            for symbol in &d.report.symbols {
                write_symbol(&mut out, symbol);
            }
        }
        if let Some(b) = &p.boundaries {
            section(
                &mut out,
                "Changed symbol boundaries",
                b.total_changed_symbols,
                b.truncated,
            );
            for s in &b.symbols {
                writeln!(
                    out,
                    "    {}:{}-{}  {}  (callers {}, callees {})",
                    s.file.escape_debug(),
                    s.lines[0],
                    s.lines[1],
                    s.symbol.escape_debug(),
                    s.direct_callers,
                    s.direct_callees
                )
                .unwrap();
                for (direction, paths) in [
                    ("Called from", &s.external_caller_files),
                    ("Calls into", &s.external_callee_files),
                ] {
                    if !paths.is_empty() {
                        writeln!(out, "      {direction} {}", paths.join(", ").escape_debug())
                            .unwrap();
                    }
                }
                for edge in &s.bridges {
                    writeln!(
                        out,
                        "      {} {}  {} via {}",
                        edge.direction,
                        edge.file.escape_debug(),
                        edge.symbol.escape_debug(),
                        edge.via_bridge
                            .as_deref()
                            .unwrap_or(&edge.edge_kind)
                            .escape_debug()
                    )
                    .unwrap();
                }
            }
        }
        out
    }
}

fn section(out: &mut String, title: &str, total: usize, truncated: bool) {
    let note = if truncated { " (truncated)" } else { "" };
    writeln!(out, "\n## {title} · {total}{note}\n").unwrap();
}

fn write_symbol(out: &mut String, s: &DeadSymbol) {
    writeln!(
        out,
        "    {}:{}-{}  {}  ({} · {:?})",
        s.file.escape_debug(),
        s.span.start_line,
        s.span.end_line,
        s.symbol.escape_debug(),
        s.reason,
        s.confidence
    )
    .unwrap();
}
