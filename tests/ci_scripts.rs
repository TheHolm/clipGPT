//! Tests of the CI pipelines that do not need the network: the cargo-deny
//! report handling of `scripts/advisory-issue.py` (skipped when `python3`
//! is not installed), and checks of `.woodpecker/release.yaml` (the
//! dependency check before any build), `deny.toml` and
//! `.github/workflows/advisories.yml` (the weekly security check on the
//! GitHub mirror). The issue script and most of these tests come from
//! TheHolm/md_viewer, which runs the same weekly check.

use std::path::{Path, PathBuf};
use std::process::Command;

/// The path of a file in the repository.
fn repo_file(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(name)
}

/// A fresh, empty directory under the system temp dir, removed again when
/// dropped (std-only, so the tests need no extra dev-dependency).
struct TempDir(PathBuf);

impl TempDir {
    /// Creates a directory unique to this process, `tag` and call.
    fn new(tag: &str) -> Self {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static COUNT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "clip_gpt-ci-{tag}-{}-{}",
            std::process::id(),
            COUNT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        TempDir(path)
    }

    /// The directory's path.
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    /// Removes the directory and everything in it.
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Runs `code` with the advisory issue script loaded as module `m`, the
/// cargo-deny sample report's text in `report`; `None` without `python3`.
fn with_issue_script(code: &str) -> Option<(bool, String)> {
    let fixture = repo_file("tests/fixtures/cargo-deny-advisories.json");
    with_script(
        "scripts/advisory-issue.py",
        &format!("report = open({fixture:?}).read()\n{code}"),
    )
}

/// Runs `code` with the Python script at `name` loaded as module `m`,
/// returning its exit status and output, or `None` without `python3`.
fn with_script(name: &str, code: &str) -> Option<(bool, String)> {
    let script = repo_file(name);
    let program = format!(
        "import importlib.util\n\
         spec = importlib.util.spec_from_file_location('m', {script:?})\n\
         m = importlib.util.module_from_spec(spec)\n\
         spec.loader.exec_module(m)\n\
         {code}\n"
    );
    let output = Command::new("python3")
        .arg("-c")
        .arg(program)
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout).to_string()
        + &String::from_utf8_lossy(&output.stderr);
    Some((output.status.success(), text))
}

/// The release pipeline's `audit` step runs the full `cargo deny check`
/// (advisories, licences, bans and sources), with a pinned, `--locked`
/// cargo-deny, before both build lanes: every build step depends on it,
/// directly or through its lane.
#[test]
fn release_audit_step_runs_cargo_deny() {
    let release = std::fs::read_to_string(repo_file(".woodpecker/release.yaml")).unwrap();
    let audit = release
        .split("\n  - name: ")
        .find(|step| step.starts_with("audit\n"))
        .expect("an audit step");
    assert!(
        audit
            .lines()
            .map(str::trim)
            .any(|l| l == "- /tmp/deny-tools/bin/cargo-deny check"),
        "audit must run the full cargo deny check:\n{audit}"
    );
    assert!(audit.contains("cargo install cargo-deny"));
    assert!(!deny_version(audit).is_empty());
    assert!(
        !release.contains("cargo-audit"),
        "cargo-audit was replaced by cargo-deny"
    );
    for lane_start in ["build-freebsd-pkg", "build-ci-tools"] {
        let step = release
            .split("\n  - name: ")
            .find(|step| step.starts_with(&format!("{lane_start}\n")))
            .unwrap_or_else(|| panic!("no step {lane_start}"));
        assert!(
            step.contains("depends_on: [audit]"),
            "{lane_start} must wait for the dependency check"
        );
    }
}

/// `deny.toml` checks the dependency graph of every target a release
/// builds (each `--target` in the release pipeline and the FreeBSD build
/// script), so a dependency only one platform pulls in can't slip past
/// it, and only crates.io is an allowed source.
#[test]
fn deny_config_covers_every_release_target() {
    let deny: toml::Table = std::fs::read_to_string(repo_file("deny.toml"))
        .unwrap()
        .parse()
        .expect("deny.toml must be valid TOML");
    let targets: Vec<&str> = deny["graph"]["targets"]
        .as_array()
        .expect("graph.targets")
        .iter()
        .map(|t| t.as_str().expect("target names are strings"))
        .collect();
    let mut built = Vec::new();
    for file in [".woodpecker/release.yaml", "scripts/ci-freebsd.sh"] {
        let text = std::fs::read_to_string(repo_file(file)).unwrap();
        for part in text.split("--target ").skip(1) {
            let target: String = part
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
                .collect();
            if !target.is_empty() {
                built.push(target);
            }
        }
    }
    assert!(built.len() >= 5, "found too few targets: {built:?}");
    for target in &built {
        assert!(
            targets.contains(&target.as_str()),
            "deny.toml's graph.targets misses {target}"
        );
    }
    assert_eq!(deny["advisories"]["yanked"].as_str(), Some("deny"));
    assert_eq!(deny["sources"]["unknown-registry"].as_str(), Some("deny"));
    assert_eq!(deny["sources"]["unknown-git"].as_str(), Some("deny"));
    let licenses: Vec<&str> = deny["licenses"]["allow"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|l| l.as_str())
        .collect();
    assert!(
        licenses.contains(&"AGPL-3.0-or-later"),
        "clipGPT's own licence"
    );
}

/// The value after `key` on the first line of `text` that starts with it
/// (after indentation), e.g. the image of a step.
fn value_of<'a>(text: &'a str, key: &str) -> &'a str {
    text.lines()
        .map(str::trim)
        .find_map(|line| line.strip_prefix(key))
        .unwrap_or_else(|| panic!("no {key}"))
        .trim()
}

/// The pinned cargo-deny version in a `cargo install cargo-deny` line.
fn deny_version(text: &str) -> &str {
    let line = text
        .lines()
        .find(|line| line.contains("cargo install cargo-deny"))
        .expect("installs cargo-deny");
    assert!(line.contains("--locked"), "not locked: {line}");
    line.split("--version ")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .expect("pinned cargo-deny")
}

/// The weekly security check keeps its shape: weekly, manual and
/// `Cargo.lock` push triggers; only the built-in token with read access to
/// the code and write access to issues; the release pipeline's image and
/// cargo-deny version, installed afresh with `--locked`; no actions at all
/// (the checkout is a plain `git fetch` of the pushed commit), so the
/// mirror can allow only TheHolm's; only the mirror runs it; and the issue
/// script gets cargo-deny's exit status.
#[test]
fn advisories_workflow_keeps_its_checks() {
    let workflow = std::fs::read_to_string(repo_file(".github/workflows/advisories.yml")).unwrap();
    let release = std::fs::read_to_string(repo_file(".woodpecker/release.yaml")).unwrap();
    for trigger in ["schedule:", "- cron: ", "workflow_dispatch:", "push:"] {
        assert!(
            workflow.lines().any(|l| l.trim().starts_with(trigger)),
            "missing trigger {trigger}"
        );
    }
    assert!(workflow.contains("branches: [master]"));
    assert!(workflow.contains("paths: [Cargo.lock, deny.toml]"));
    assert!(
        workflow.contains("permissions:\n  contents: read\n  issues: write\n\n"),
        "permissions must be exactly contents: read and issues: write"
    );
    assert_eq!(workflow.matches("permissions:").count(), 1);
    assert_eq!(
        value_of(&workflow, "container:"),
        format!("rust:{}", value_of(&release, "image: rust:")),
        "the check must run in the release pipeline's image"
    );
    assert_eq!(deny_version(&workflow), deny_version(&release));
    assert!(workflow.contains("cargo deny --format json check advisories 2> deny-report.json"));
    assert!(workflow.contains("--deny-exit \"$DENY_STATUS\""));
    assert!(workflow.contains("if: github.repository == 'TheHolm/clipGPT'"));
    assert!(workflow.contains("runs-on: ubuntu-latest"));
    for line in workflow.lines().map(str::trim) {
        assert!(
            !line.starts_with("uses:") && !line.starts_with("- uses:"),
            "the workflow uses no actions (the mirror allows only TheHolm's): {line}"
        );
    }
    assert!(workflow.contains(
        "git fetch -q --depth 1 \"https://github.com/$GITHUB_REPOSITORY\" \"$GITHUB_SHA\""
    ));

    for (index, _) in workflow.match_indices("secrets.") {
        assert!(
            workflow[index..].starts_with("secrets.GITHUB_TOKEN"),
            "only GITHUB_TOKEN may be used"
        );
    }
    assert!(!workflow.contains("contents: write"));
    assert!(!workflow.contains("pull-requests"));
}

/// A real cargo-deny 0.22.2 report (trimmed) gives its two vulnerabilities
/// and its yanked crate, with the fix from the `Solution:` note or "none
/// known", sorted by crate; the issue body lists them with a fingerprint
/// that does not depend on the order of the report, and nothing from the
/// log lines.
#[test]
fn advisory_report_is_read() {
    let Some((ok, out)) = with_issue_script(
        "import json\n\
         found = m.parse_report(report, 1)\n\
         for f in found:\n    print(json.dumps(f, sort_keys=True))\n\
         flipped = '\\n'.join(reversed(report.splitlines()))\n\
         print(m.fingerprint(m.parse_report(flipped, 1)) == m.fingerprint(found))\n\
         print(m.issue_body(found))",
    ) else {
        return;
    };
    assert!(ok, "{out}");
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(
        lines[0],
        r#"{"crate": "smallvec", "fix": "Upgrade to >=0.6.14, <1.0.0 OR >=1.6.1", "id": "RUSTSEC-2021-0003", "kind": "vulnerability", "title": "Buffer overflow in SmallVec\\:\\:insert\\_many", "version": "1.6.0"}"#
    );
    assert_eq!(
        lines[1],
        r#"{"crate": "smallvec", "fix": "update to a version that is not yanked", "id": "", "kind": "yanked", "title": "", "version": "1.13.0"}"#
    );
    assert_eq!(
        lines[2],
        r#"{"crate": "time", "fix": "none known", "id": "RUSTSEC-2020-0071", "kind": "vulnerability", "title": "Potential segfault in the time crate", "version": "0.1.43"}"#
    );
    assert_eq!(lines[3], "True", "the fingerprint ignores report order");
    let body = lines[4..].join("\n");
    assert!(body.contains(
        "| yanked | - | - | `smallvec` | `1.13.0` | `update to a version that is not yanked` |"
    ));
    assert!(body.contains("[RUSTSEC-2020-0071](https://rustsec.org/advisories/RUSTSEC-2020-0071)"));
    assert!(body.contains("<!-- cargo-deny-findings: "));
    assert!(
        !body.contains("log line"),
        "log lines must never reach the issue"
    );
    assert!(
        !body.contains("vuln =") && !body.contains("`vuln`") && !body.contains("registry+"),
        "dependency graphs and spans stay out of the issue"
    );
}

/// Text from a report is never passed through raw: a title with link,
/// HTML, mention and table syntax is escaped, and an ID, crate, version or
/// fix that does not match its strict pattern is replaced.
#[test]
fn advisory_issue_text_is_sanitised() {
    let Some((ok, out)) = with_issue_script(
        "fields = {'code': 'vulnerability', 'severity': 'error',\n\
         'advisory': {'id': 'RUSTSEC-1](http://x)', 'title': '[a](http://x) <img> @user |\\n\\tb'},\n\
         'graphs': [{'Krate': {'name': 'a b', 'version': '1.0`'}}],\n\
         'notes': ['Solution: upgrade `now`', 'Advisory: https://example.org']}\n\
         print(m.finding_from(fields))\n\
         print(m.table([m.finding_from(fields)]).splitlines()[2])",
    ) else {
        return;
    };
    assert!(ok, "{out}");
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(
        lines[0],
        r"{'kind': 'vulnerability', 'id': '', 'title': '\\[a\\]\\(http\\:\\/\\/x\\) \\<img\\> \\@user \\| b', 'crate': '?', 'version': '?', 'fix': 'see the advisory'}"
    );
    assert_eq!(
        lines[1],
        r"| vulnerability | - | \[a\]\(http\:\/\/x\) \<img\> \@user \| b | `?` | `?` | `see the advisory` |"
    );
}

/// A report that cannot be trusted is an error that leaves the issue
/// alone: no summary (e.g. the advisory database could not be fetched), a
/// failing run with no findings, a passing run with findings, or a summary
/// count that differs from the findings read.
#[test]
fn untrusted_advisory_report_is_refused() {
    let check =
        |code: &str| with_issue_script(&format!("m.parse_report({code})\nprint('accepted')"));
    let Some((ok, out)) = check("report, 1") else {
        return;
    };
    assert!(ok && out.contains("accepted"), "{out}");
    let summary = r#"'{"fields":{"advisories":{"errors":0}},"type":"summary"}'"#;
    let log = r#"'{"fields":{"level":"ERROR","message":"failed to fetch"},"type":"log"}'"#;
    for (code, error) in [
        (format!("{log}, 1"), "has no summary"),
        (format!("{summary}, 1"), "failed without findings"),
        ("report, 0".to_string(), "passed with findings"),
        (
            "report.replace('\"errors\":3', '\"errors\":2'), 1".to_string(),
            "counts 2 errors but 3 were read",
        ),
    ] {
        let (ok, out) = check(&code).unwrap();
        assert!(!ok, "accepted {code}");
        assert!(out.contains(error), "{code}: {out}");
        assert!(out.contains("issue left untouched"), "{out}");
    }
    let (ok, out) = check(&format!("{summary}, 0")).unwrap();
    assert!(ok, "a clean pass is accepted: {out}");
}

/// The issue action follows the findings: open when there is no issue,
/// nothing when the issue already lists the same findings, a comment and
/// new body when they changed, close when the check passes, and nothing
/// when it passes with no issue.
#[test]
fn advisory_issue_action_follows_findings() {
    let Some((ok, out)) = with_issue_script(
        "found = m.parse_report(report, 1)\n\
         body = m.issue_body(found)\n\
         print(m.decide(found, None)[0])\n\
         print(m.decide(found, {'number': 7, 'body': body}))\n\
         changed = m.decide(found[:1], {'number': 7, 'body': body})\n\
         print(changed[0], changed[1], changed[3].startswith('The findings changed'))\n\
         print(m.decide([], {'number': 7, 'body': body})[:2])\n\
         print(m.decide([], None))\n\
         print(m.decide(found, {'number': 7, 'body': 'edited by hand'})[0])",
    ) else {
        return;
    };
    assert!(ok, "{out}");
    assert_eq!(
        out.lines().collect::<Vec<_>>(),
        [
            "open",
            "('none',)",
            "update 7 True",
            "('close', 7)",
            "('none',)",
            "update",
        ]
    );
}

/// The script run end to end against a stand-in `gh` on `PATH` that logs
/// its calls: findings with no open issue create the label and the issue
/// with the body on stdin; a passing run with an open issue comments and
/// closes it; a failing run with no findings calls `gh` not at all.
#[test]
fn advisory_issue_script_drives_gh() {
    if Command::new("python3").arg("--version").output().is_err() {
        return;
    }
    let dir = TempDir::new("advisory-issue");
    let log = dir.path().join("gh.log");
    let gh = dir.path().join("gh");
    std::fs::write(
        &gh,
        "#!/usr/bin/env python3\n\
         import os, sys\n\
         args = sys.argv[1:]\n\
         stdin = sys.stdin.read() if '-' in args else ''\n\
         with open(os.environ['GH_LOG'], 'a') as log:\n    \
             log.write(' '.join(args) + '\\n' + stdin + '\\n---\\n')\n\
         if args[:2] == ['issue', 'list']:\n    \
             print(os.environ['GH_ISSUES'])\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let clean = dir.path().join("clean.json");
    std::fs::write(
        &clean,
        r#"{"fields":{"advisories":{"errors":0,"helps":0,"notes":0,"warnings":0}},"type":"summary"}"#,
    )
    .unwrap();
    let path = format!(
        "{}:{}",
        dir.path().display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let run = |report: &Path, status: &str, issues: &str| {
        let _ = std::fs::remove_file(&log);
        let output = Command::new("python3")
            .arg(repo_file("scripts/advisory-issue.py"))
            .args(["--deny-exit", status])
            .arg(report)
            .env("PATH", &path)
            .env("GH_LOG", &log)
            .env("GH_ISSUES", issues)
            .output()
            .unwrap();
        let calls = std::fs::read_to_string(&log).unwrap_or_default();
        (
            output.status.success(),
            calls,
            String::from_utf8_lossy(&output.stderr).to_string(),
        )
    };
    let fixture = repo_file("tests/fixtures/cargo-deny-advisories.json");

    let (ok, calls, err) = run(&fixture, "1", "[]");
    assert!(ok, "{err}");
    let commands: Vec<&str> = calls
        .split("\n---\n")
        .filter_map(|call| call.lines().next())
        .collect();
    assert_eq!(
        commands[0],
        "issue list --label cargo-deny --state open --json number,body --limit 20"
    );
    assert!(
        commands[1].starts_with("label create cargo-deny "),
        "{calls}"
    );
    assert!(
        commands[2].starts_with("issue create --title ")
            && commands[2].ends_with("--label cargo-deny --body-file -"),
        "{calls}"
    );
    assert!(
        calls.contains("| `time` | `0.1.43` |"),
        "body on stdin: {calls}"
    );

    let (ok, calls, err) = run(&clean, "0", r#"[{"number": 12, "body": "x"}]"#);
    assert!(ok, "{err}");
    let commands: Vec<&str> = calls
        .split("\n---\n")
        .filter_map(|call| call.lines().next())
        .collect();
    assert_eq!(
        &commands[1..],
        ["issue comment 12 --body-file -", "issue close 12"]
    );

    let (ok, calls, err) = run(&clean, "1", "[]");
    assert!(!ok);
    assert!(err.contains("failed without findings"), "{err}");
    assert!(calls.is_empty(), "gh must not be called: {calls}");
}
