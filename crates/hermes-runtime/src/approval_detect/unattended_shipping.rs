//! Unattended-turn code-shipping guard (upstream `#163453`).
//!
//! When a turn runs unattended (cron, single-query headless, etc.), commands that ship code to a
//! remote repository — `gh pr merge`, `gh release create|edit|upload|delete`, mutating `gh api`
//! calls, `git push` to `main`/`master` (or without an explicit non-default refspec), and direct
//! mutating HTTP requests to `api.github.com` — are refused even if `cron_mode: approve` or
//! `approvals.mode: off` is configured.

use super::budget::with_budget;
use super::hardline::hardline_detection_variants;
use super::normalize::HomeEnv;
use super::shell_tokens::{iter_top_level_shell_segments, shell_segment_tokens};
use super::shell_words::deobfuscate_shell_word_for_detection;
use super::wrapper_prefix::strip_wrapper_prefixes;

/// Return a description if `command` attempts to merge, release, write via the GitHub API, or push
/// to `main`/`master` (or an unspecified/bulk refspec).
pub fn detect_unattended_shipping_command(command: &str, env: &HomeEnv) -> Option<&'static str> {
    if command.trim().is_empty() {
        return None;
    }
    with_budget(command.chars().count(), || {
        let mut variants = Vec::new();
        variants.push(command.to_owned());
        let mut capped = Vec::new();
        if let Ok(extra) = hardline_detection_variants(command, &mut capped, env) {
            variants.extend(extra);
        }
        variants.extend(capped);
        for variant in variants {
            if let Some(reason) = scan_variant(&variant) {
                return Some(reason);
            }
            if let Ok(peeled) = strip_wrapper_prefixes(&variant) {
                if peeled != variant {
                    if let Some(reason) = scan_variant(&peeled) {
                        return Some(reason);
                    }
                }
            }
        }
        None
    })
}

fn scan_variant(variant: &str) -> Option<&'static str> {
    let segments = iter_top_level_shell_segments(variant).ok()?;
    for seg in segments {
        let Some(raw_tokens) = shell_segment_tokens(&seg, 0) else {
            continue;
        };
        let mut tokens: Vec<String> = Vec::with_capacity(raw_tokens.len());
        for tok in raw_tokens {
            let clean = deobfuscate_shell_word_for_detection(&tok).unwrap_or(tok);
            tokens.push(clean);
        }
        if let Some(reason) = classify_segment_tokens(&tokens) {
            return Some(reason);
        }
    }
    None
}

fn is_env_assignment(token: &str) -> bool {
    let Some((name, _)) = token.split_once('=') else {
        return false;
    };
    !name.is_empty()
        && name
            .bytes()
            .enumerate()
            .all(|(i, b)| b == b'_' || b.is_ascii_alphabetic() || (i > 0 && b.is_ascii_digit()))
}

fn basename_lower(token: &str) -> String {
    let base = token.rsplit(['/', '\\']).next().unwrap_or("");
    base.strip_suffix(".exe")
        .or_else(|| base.strip_suffix(".EXE"))
        .unwrap_or(base)
        .to_ascii_lowercase()
}

fn classify_segment_tokens(tokens: &[String]) -> Option<&'static str> {
    let mut start = 0;
    while start < tokens.len() && is_env_assignment(&tokens[start]) {
        start += 1;
    }
    let slice = &tokens[start..];
    let first = slice.first()?;
    let cmd = basename_lower(first);
    let args = &slice[1..];
    match cmd.as_str() {
        "git" => check_git(args),
        "gh" => check_gh(args),
        "curl" | "wget" => check_http_github_write(&cmd, args),
        _ => None,
    }
}

fn check_git(args: &[String]) -> Option<&'static str> {
    // Skip git global options before the subcommand.
    let mut i = 0;
    while i < args.len() {
        let tok = args[i].as_str();
        if tok == "--" {
            return None;
        }
        if !tok.starts_with('-') {
            break;
        }
        if matches!(
            tok,
            "-C" | "-c"
                | "--git-dir"
                | "--work-tree"
                | "--namespace"
                | "--super-prefix"
                | "--config-env"
        ) {
            i += 2;
        } else {
            i += 1;
        }
    }
    let subcmd = args.get(i)?.to_ascii_lowercase();
    if subcmd != "push" {
        return None;
    }
    let push_args = &args[i + 1..];
    let mut positionals: Vec<&str> = Vec::new();
    let mut after_double_dash = false;
    let mut all_or_mirror = false;
    let mut j = 0;
    while j < push_args.len() {
        let tok = push_args[j].as_str();
        if !after_double_dash && tok == "--" {
            after_double_dash = true;
            j += 1;
            continue;
        }
        if !after_double_dash && tok.starts_with('-') {
            if tok == "--dry-run" || tok == "-n" {
                return None;
            }
            if tok == "--all" || tok == "--mirror" {
                all_or_mirror = true;
            }
            if matches!(
                tok,
                "-o" | "--push-option" | "--repo" | "--receive-pack" | "--exec" | "--signed"
            ) {
                j += 2;
            } else {
                j += 1;
            }
            continue;
        }
        positionals.push(tok);
        j += 1;
    }
    if all_or_mirror {
        return Some("git push --all/--mirror in unattended turn");
    }
    // Bare `git push` or `git push origin` without an explicit non-default refspec can push main/master.
    if positionals.len() < 2 {
        return Some("git push without explicit non-default branch in unattended turn");
    }
    for refspec in &positionals[1..] {
        if refspec_targets_default_branch(refspec) {
            return Some("git push to main/master in unattended turn");
        }
    }
    None
}

fn refspec_targets_default_branch(refspec: &str) -> bool {
    let target = match refspec.split_once(':') {
        Some((_, dst)) => dst,
        None => refspec,
    };
    let normalized = target
        .trim_start_matches('+')
        .strip_prefix("refs/heads/")
        .unwrap_or_else(|| target.trim_start_matches('+'));
    matches!(
        normalized.to_ascii_lowercase().as_str(),
        "main" | "master" | "head"
    )
}

fn check_gh(args: &[String]) -> Option<&'static str> {
    // Collect non-option positional subcommand tokens (skipping global `-R/--repo` value).
    let mut subcmds: Vec<(usize, String)> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let tok = args[i].as_str();
        if tok == "--" {
            break;
        }
        if tok.starts_with('-') {
            if matches!(tok, "-R" | "--repo") {
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        subcmds.push((i, tok.to_ascii_lowercase()));
        if subcmds.len() >= 2 {
            break;
        }
        i += 1;
    }
    let (first_idx, first) = subcmds.first()?;
    match first.as_str() {
        "pr" => {
            if subcmds.get(1).is_some_and(|(_, s)| s == "merge") {
                return Some("gh pr merge in unattended turn");
            }
            None
        }
        "release" => {
            if subcmds
                .get(1)
                .is_some_and(|(_, s)| matches!(s.as_str(), "create" | "edit" | "upload" | "delete"))
            {
                return Some("gh release mutation in unattended turn");
            }
            None
        }
        "api" => check_gh_api(&args[*first_idx + 1..]),
        _ => None,
    }
}

fn check_gh_api(args: &[String]) -> Option<&'static str> {
    let mut explicit_method: Option<String> = None;
    let mut has_body_field = false;
    let mut i = 0;
    while i < args.len() {
        let tok = args[i].as_str();
        if tok == "--" {
            break;
        }
        if tok == "-X" || tok == "--method" {
            if let Some(m) = args.get(i + 1) {
                explicit_method = Some(m.to_ascii_uppercase());
            }
            i += 2;
            continue;
        }
        if let Some(m) = tok
            .strip_prefix("--method=")
            .or_else(|| tok.strip_prefix("-X"))
            .filter(|s| !s.is_empty())
        {
            explicit_method = Some(m.to_ascii_uppercase());
            i += 1;
            continue;
        }
        if matches!(tok, "-f" | "-F" | "--field" | "--raw-field" | "--input")
            || tok.starts_with("--field=")
            || tok.starts_with("--raw-field=")
            || tok.starts_with("--input=")
            || (tok.starts_with("-f") && tok.len() > 2)
            || (tok.starts_with("-F") && tok.len() > 2)
        {
            has_body_field = true;
            if matches!(tok, "-f" | "-F" | "--field" | "--raw-field" | "--input") {
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        i += 1;
    }
    match explicit_method.as_deref() {
        Some("GET" | "HEAD") => None,
        Some("POST" | "PUT" | "PATCH" | "DELETE") => Some("gh api write in unattended turn"),
        Some(_) => Some("gh api write in unattended turn"),
        None if has_body_field => Some("gh api write in unattended turn"),
        None => None,
    }
}

fn check_http_github_write(cmd: &str, args: &[String]) -> Option<&'static str> {
    let hits_github_api = args
        .iter()
        .any(|arg| arg.to_ascii_lowercase().contains("api.github.com"));
    if !hits_github_api {
        return None;
    }
    let mut explicit_method: Option<String> = None;
    let mut has_body = false;
    let mut i = 0;
    while i < args.len() {
        let tok = args[i].as_str();
        if cmd == "curl" {
            if tok == "-X" || tok == "--request" {
                if let Some(m) = args.get(i + 1) {
                    explicit_method = Some(m.to_ascii_uppercase());
                }
                i += 2;
                continue;
            }
            if let Some(m) = tok
                .strip_prefix("--request=")
                .or_else(|| tok.strip_prefix("-X"))
                .filter(|s| !s.is_empty())
            {
                explicit_method = Some(m.to_ascii_uppercase());
                i += 1;
                continue;
            }
            if matches!(
                tok,
                "-d" | "--data"
                    | "--data-raw"
                    | "--data-binary"
                    | "--data-urlencode"
                    | "--json"
                    | "-F"
                    | "--form"
            ) || tok.starts_with("--data=")
                || tok.starts_with("--data-raw=")
                || tok.starts_with("--data-binary=")
                || tok.starts_with("--json=")
                || tok.starts_with("--form=")
            {
                has_body = true;
            }
        } else if cmd == "wget" {
            if let Some(m) = tok.strip_prefix("--method=") {
                explicit_method = Some(m.to_ascii_uppercase());
            } else if tok == "--method" {
                if let Some(m) = args.get(i + 1) {
                    explicit_method = Some(m.to_ascii_uppercase());
                }
                i += 2;
                continue;
            } else if tok == "--post-data"
                || tok == "--post-file"
                || tok.starts_with("--post-data=")
                || tok.starts_with("--post-file=")
                || tok.starts_with("--body-data=")
                || tok.starts_with("--body-file=")
            {
                has_body = true;
            }
        }
        i += 1;
    }
    match explicit_method.as_deref() {
        Some("GET" | "HEAD") => None,
        Some(_) => Some("GitHub API write via HTTP client in unattended turn"),
        None if has_body => Some("GitHub API write via HTTP client in unattended turn"),
        None => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env() -> HomeEnv {
        HomeEnv::from_process()
    }

    #[test]
    fn blocks_shipping_commands_in_direct_and_wrapped_forms() {
        let e = env();
        for cmd in [
            "gh pr merge 60 --squash --delete-branch",
            "gh -R owner/repo pr merge 60",
            "gh release create v1.0.0 --notes hi",
            "gh release delete v1.0.0 -y",
            "gh api -X POST repos/o/r/pulls/1/merge",
            "gh api --method=PUT repos/o/r/pulls/1/merge",
            "gh api repos/o/r/releases -f tag_name=v1.0.0",
            "git push origin main",
            "git push origin master",
            "git -C /repo push origin HEAD:refs/heads/main",
            "git push --force origin +feat:main",
            "git push",
            "git push origin",
            "git push --all origin",
            "git push --mirror origin",
            "sh -c 'gh pr merge 61'",
            "bash -c -e 'git push origin main'",
            "sudo gh pr merge 62",
            "flock /tmp/lock git push origin main",
            "echo ok && gh pr merge 63",
            "curl -X POST https://api.github.com/repos/o/r/pulls/1/merge -d '{}'",
        ] {
            assert!(
                detect_unattended_shipping_command(cmd, &e).is_some(),
                "expected shipping guard to block: {cmd}"
            );
        }
    }

    #[test]
    fn allows_safe_git_and_readonly_gh_commands() {
        let e = env();
        for cmd in [
            "git status",
            "git diff HEAD~1",
            "git push --dry-run origin main",
            "git push origin feat/my-branch",
            "git push origin HEAD:refs/heads/feat/my-branch",
            "gh pr list",
            "gh pr view 60",
            "gh release list",
            "gh api repos/o/r/pulls",
            "gh api -X GET repos/o/r/pulls -f state=open",
            "curl -s https://api.github.com/repos/o/r/pulls",
            "echo 'gh pr merge 60'",
        ] {
            assert!(
                detect_unattended_shipping_command(cmd, &e).is_none(),
                "expected shipping guard to allow: {cmd}"
            );
        }
    }
}
