#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Discovers later commits/CLs in a chain and fetches targeted diffs.

Supports local Git/jj descendant stacks and Gerrit relation chains (for GoB
hosts via `rpcget` -> `gob-curl` -> `curl` fallback, for non-GoB hosts via
`curl`, plus optional `--related-json`). Read-only on both the repository and
Gerrit. Fails open on external/Gerrit auth, SSO, network, or lookup errors by
recording sanitized warnings so callers never halt the review and stay
conservative (failing closed to KEEP) when evidence is incomplete.

Usage:
  chain_context.py discover --repo-root=DIR --rev=SHA --out=FILE [...]
  chain_context.py fetch-diffs --index=FILE --repo-root=DIR --out-dir=DIR [...]
"""

import argparse
import dataclasses
import json
import pathlib
import re
import shutil
import subprocess
import sys
import typing
import urllib.parse
from collections.abc import Collection, Mapping, Sequence, Set
from typing import Any

_DEFAULT_MAX_DESCENDANTS = 25
_DEFAULT_TIMEOUT_SECS = 8.0
_DEFAULT_MAX_FILE_BYTES = 16384
_DEFAULT_MAX_TOTAL_BYTES = 65536
_XSSI_PREFIX = ")]}'"
_UPSTREAM_REFS = ("JIRI_HEAD", "origin/main")
_SPECIAL_GERRIT_FILES = frozenset({"/COMMIT_MSG", "/MERGE_LIST"})
_JJ_CHANGE_ID_TEMPLATE = (
    'trailers.filter(|t| t.key() == "Change-Id")'
    '.map(|t| t.value() ++ "\\n").join("")'
)
_JJ_FILES_TEMPLATE = (
    "diff.files().map(|e| e.status_char() ++ "
    '"\\t" ++ e.source().path() ++ "\\t" ++ e.path() ++ "\\n").join("")'
)
_JJ_BATCH_TEMPLATE = (
    '"\\x1e" ++ commit_id ++ "\\x1f" ++ description.first_line() ++ "\\x1f" ++ '
    + _JJ_CHANGE_ID_TEMPLATE
    + ' ++ "\\x1f" ++ '
    + _JJ_FILES_TEMPLATE
)
_REBASE_TODO_RE = re.compile(
    r"^\s*(pick|p|reword|r|edit|e|squash|s|fixup|f)\s+", re.M
)
_UNTRUSTED_CLOSE_TAG = "</untrusted_chain_data>"
_UNTRUSTED_CLOSE_RE = re.compile(
    r"</\s*untrusted_chain_data\s*>", re.IGNORECASE
)
_UNTRUSTED_CLOSE_ESCAPED = "</untrusted_chain_data_escaped>"
_GOB_HOST_SUFFIXES = (".googlesource.com", ".git.corp.google.com")
_GOB_TRANSPORTS = ("rpcget", "gob-curl", "curl")
_NON_GOB_TRANSPORTS = ("curl",)
_MAX_ERROR_DETAIL_CHARS = 300
_RPCGET_HTTP_404_RE = re.compile(
    r"server returned response code:\s*404\b", re.IGNORECASE
)
_CURL_HTTP_404_RE = re.compile(r"returned error:\s*404\b", re.IGNORECASE)
_AGENT_HALT_SUFFIX_RE = re.compile(
    r"(?:[.;:]\s*|\s+)?AI agents? cannot run [`'\"]?gcert[`'\"]?\b.*",
    re.IGNORECASE | re.DOTALL,
)


class _CommandError(RuntimeError):
    """Raised when a subprocess invocation fails or times out."""


class _GerritError(RuntimeError):
    """Raised when a Gerrit REST request or response parse fails."""


@dataclasses.dataclass(frozen=True)
class _FileChange:
    path: str
    old_path: str | None
    status: str

    def to_dict(self) -> Mapping[str, Any]:
        payload: dict[str, Any] = {"path": self.path, "status": self.status}
        if self.old_path is not None:
            payload["old_path"] = self.old_path
        return payload


@dataclasses.dataclass(frozen=True)
class _ChainEntry:
    source: str
    entry_id: str
    sha: str | None
    change_number: int | None
    revision: int | None
    change_id: str | None
    status: str
    work_in_progress: bool
    stale: bool
    subject: str
    files: Sequence[_FileChange]

    def to_dict(self) -> Mapping[str, Any]:
        return {
            "source": self.source,
            "id": self.entry_id,
            "sha": self.sha,
            "change_number": self.change_number,
            "revision": self.revision,
            "change_id": self.change_id,
            "status": self.status,
            "work_in_progress": self.work_in_progress,
            "stale": self.stale,
            "subject": self.subject,
            "files": tuple(fc.to_dict() for fc in self.files),
        }


@dataclasses.dataclass(frozen=True)
class _DiscoveryOutcome:
    entries: Sequence[_ChainEntry]
    warnings: Sequence[str]


def _run_command(args: Sequence[str], cwd: pathlib.Path, timeout: float) -> str:
    try:
        completed = subprocess.run(
            args,
            cwd=cwd,
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            check=True,
            timeout=timeout,
        )
    except FileNotFoundError as err:
        raise _CommandError(f"command not found: {args[0]}") from err
    except subprocess.TimeoutExpired as err:
        raise _CommandError(
            f"command timed out after {timeout}s: {' '.join(args)}"
        ) from err
    except subprocess.CalledProcessError as err:
        detail = (err.stderr or err.stdout or "").strip()[:300]
        raise _CommandError(
            f"command failed (exit {err.returncode}): {' '.join(args)}: "
            f"{detail}"
        ) from err
    return completed.stdout


def _detect_vcs(repo_root: pathlib.Path, requested_vcs: str | None) -> str:
    if requested_vcs is not None:
        return requested_vcs
    return "jj" if (repo_root / ".jj").is_dir() else "git"


def _split_csv(raw: str | None) -> Sequence[str]:
    if raw is None:
        return ()
    return tuple(item.strip() for item in raw.split(",") if item.strip())


def _safe_filename(entry_id: str) -> str:
    return re.sub(r"[^A-Za-z0-9._-]", "_", entry_id)


def _escape_untrusted_text(text: str) -> str:
    return _UNTRUSTED_CLOSE_RE.sub(_UNTRUSTED_CLOSE_ESCAPED, text)


def _non_negative_int(raw: str) -> int:
    try:
        value = int(raw)
    except ValueError as err:
        raise argparse.ArgumentTypeError(
            f"invalid non-negative int value: {raw!r}"
        ) from err
    if value < 0:
        raise argparse.ArgumentTypeError(
            f"value must be non-negative, got {value}"
        )
    return value


def _common_prefix(
    sequences: Sequence[Sequence[str]],
) -> Sequence[str]:
    if not sequences:
        return ()
    prefix = list(sequences[0])
    for seq in sequences[1:]:
        limit = min(len(prefix), len(seq))
        matched = 0
        while matched < limit and prefix[matched] == seq[matched]:
            matched += 1
        prefix = prefix[:matched]
        if not prefix:
            break
    return tuple(prefix)


def _last_non_empty_line(raw: str) -> str | None:
    lines = tuple(
        stripped for line in raw.splitlines() if (stripped := line.strip())
    )
    return lines[-1] if lines else None


def _jj_log(
    repo_root: pathlib.Path,
    revset: str,
    template: str,
    timeout: float,
    reversed_order: bool,
) -> str:
    extra = ("--reversed",) if reversed_order else ()
    return _run_command(
        (
            "jj",
            "log",
            "--ignore-working-copy",
            "-r",
            revset,
            *extra,
            "--no-graph",
            "--color=never",
            "--no-pager",
            "-T",
            template,
        ),
        repo_root,
        timeout,
    )


def _jj_quote_root_file(path: str) -> str:
    escaped = path.replace("\\", "\\\\").replace('"', '\\"')
    return f'root-file:"{escaped}"'


def _maximal_chains(
    named_chains: Sequence[tuple[str, Sequence[str]]],
) -> Sequence[tuple[str, Sequence[str]]]:
    by_chain = {
        tuple(chain): name for name, chain in sorted(named_chains, reverse=True)
    }
    unique_chains = tuple((name, chain) for chain, name in by_chain.items())
    maximal = []
    for idx, (name, chain) in enumerate(unique_chains):
        is_strict_prefix = any(
            other_idx != idx
            and len(other_chain) > len(chain)
            and other_chain[: len(chain)] == chain
            for other_idx, (_, other_chain) in enumerate(unique_chains)
        )
        if not is_strict_prefix:
            maximal.append((name, chain))
    return tuple(maximal)


def _is_git_ancestor(
    repo_root: pathlib.Path, ancestor: str, ref: str, timeout: float
) -> bool:
    args = ("git", "merge-base", "--is-ancestor", ancestor, ref)
    try:
        completed = subprocess.run(
            args,
            cwd=repo_root,
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            check=False,
            timeout=timeout,
        )
    except FileNotFoundError as err:
        raise _CommandError(f"command not found: {args[0]}") from err
    except subprocess.TimeoutExpired as err:
        raise _CommandError(
            f"command timed out after {timeout}s: {' '.join(args)}"
        ) from err
    return completed.returncode == 0


def _git_linear_range(
    repo_root: pathlib.Path, base_sha: str, tip_sha: str, timeout: float
) -> Sequence[str] | None:
    """Returns non-merge first-parent descendants of base_sha up to tip_sha.

    Returns None when base_sha is only reachable through a non-first-parent
    merge (not on tip_sha's first-parent line).
    """
    output = _run_command(
        (
            "git",
            "rev-list",
            "--reverse",
            "--first-parent",
            "--parents",
            f"{base_sha}..{tip_sha}",
        ),
        repo_root,
        timeout,
    )
    lines = tuple(line for line in output.splitlines() if line)
    if not lines:
        return ()
    first_parts = lines[0].split()
    if len(first_parts) < 2 or first_parts[1] != base_sha:
        return None
    return tuple(parts[0] for line in lines if len(parts := line.split()) == 2)


def _parse_git_name_status(lines: Collection[str]) -> Sequence[_FileChange]:
    changes = []
    for line in lines:
        if not line:
            continue
        parts = line.split("\t")
        if len(parts) < 2:
            continue
        status_code = parts[0]
        if status_code[:1] in ("R", "C") and len(parts) >= 3:
            changes.append(
                _FileChange(
                    path=parts[2], old_path=parts[1], status=status_code[:1]
                )
            )
        else:
            changes.append(
                _FileChange(path=parts[1], old_path=None, status=status_code)
            )
    return tuple(changes)


def _load_git_entries(
    repo_root: pathlib.Path, shas: Sequence[str], timeout: float
) -> Sequence[_ChainEntry]:
    if not shas:
        return ()
    output = _run_command(
        (
            "git",
            "log",
            "--no-walk=unsorted",
            "-M",
            "--name-status",
            "--format=%x1e%H%x1f%s%x1f%(trailers:key=Change-Id,valueonly)%x1f",
            *shas,
        ),
        repo_root,
        timeout,
    )
    entries = []
    for record in output.split("\x1e"):
        if not record.strip():
            continue
        fields = record.split("\x1f", 3)
        if len(fields) < 4:
            continue
        sha = fields[0].strip()
        subject = fields[1].strip()
        change_id = _last_non_empty_line(fields[2])
        files = _parse_git_name_status(fields[3].splitlines())
        if not files:
            continue
        entries.append(
            _ChainEntry(
                source="local",
                entry_id=f"local:{sha[:12]}",
                sha=sha,
                change_number=None,
                revision=None,
                change_id=change_id,
                status="LOCAL",
                work_in_progress=False,
                stale=False,
                subject=subject,
                files=files,
            )
        )
    return tuple(entries)


def _check_git_rebase_in_progress(
    repo_root: pathlib.Path, timeout: float
) -> str | None:
    git_dir_raw = _run_command(
        ("git", "rev-parse", "--git-dir"), repo_root, timeout
    ).strip()
    git_dir = pathlib.Path(git_dir_raw)
    if not git_dir.is_absolute():
        git_dir = repo_root / git_dir
    todo_path = git_dir / "rebase-merge" / "git-rebase-todo"
    if not todo_path.is_file():
        return None
    todo_text = todo_path.read_text(encoding="utf-8", errors="replace")
    if _REBASE_TODO_RE.search(todo_text) is None:
        return None
    return (
        "interactive rebase in progress; remaining unapplied picks were not "
        "inspected (pass --chain-tip to select a ref)"
    )


def _resolve_target_meta(
    repo_root: pathlib.Path, vcs: str, rev: str, timeout: float
) -> tuple[str, str | None]:
    if vcs == "jj":
        target_sha = _jj_log(
            repo_root, rev, "commit_id", timeout, reversed_order=False
        ).strip()
        raw_trailers = _jj_log(
            repo_root,
            target_sha,
            _JJ_CHANGE_ID_TEMPLATE,
            timeout,
            reversed_order=False,
        )
    else:
        target_sha = _run_command(
            ("git", "rev-parse", f"{rev}^{{commit}}"), repo_root, timeout
        ).strip()
        raw_trailers = _run_command(
            (
                "git",
                "show",
                "-s",
                "--format=%(trailers:key=Change-Id,valueonly)",
                target_sha,
            ),
            repo_root,
            timeout,
        )
    return target_sha, _last_non_empty_line(raw_trailers)


def _discover_git_descendants(
    repo_root: pathlib.Path,
    rev: str,
    chain_tip: str | None,
    max_descendants: int,
    timeout: float,
) -> tuple[str, str | None, _DiscoveryOutcome]:
    target_sha, target_change_id = _resolve_target_meta(
        repo_root, "git", rev, timeout
    )
    warnings: list[str] = []

    if (
        rebase_warn := _check_git_rebase_in_progress(repo_root, timeout)
    ) is not None:
        warnings.append(rebase_warn)

    selected_shas: Sequence[str]
    if chain_tip is not None:
        tip_sha = _run_command(
            ("git", "rev-parse", f"{chain_tip}^{{commit}}"), repo_root, timeout
        ).strip()
        if not _is_git_ancestor(repo_root, target_sha, tip_sha, timeout):
            warnings.append(
                f"--chain-tip {chain_tip!r} is not a descendant of {target_sha[:12]}"
            )
            return (
                target_sha,
                target_change_id,
                _DiscoveryOutcome(entries=(), warnings=tuple(warnings)),
            )
        tip_range = _git_linear_range(repo_root, target_sha, tip_sha, timeout)
        if tip_range is None:
            warnings.append(
                f"--chain-tip {chain_tip!r} merges {target_sha[:12]} as a "
                "non-first parent; skipped"
            )
            selected_shas = ()
        else:
            selected_shas = tip_range
    elif any(
        _is_git_ancestor(repo_root, target_sha, ref, timeout)
        for ref in _UPSTREAM_REFS
    ):
        selected_shas = ()
    else:
        refs_out = _run_command(
            (
                "git",
                "for-each-ref",
                f"--contains={target_sha}",
                "--format=%(refname:short)\t%(objectname)",
                "refs/heads/",
            ),
            repo_root,
            timeout,
        )
        named_chains = []
        for line in refs_out.splitlines():
            if "\t" not in line:
                continue
            branch, branch_sha = line.split("\t", 1)
            if branch_sha == target_sha:
                continue
            chain = _git_linear_range(
                repo_root, target_sha, branch_sha, timeout
            )
            if chain is None:
                warnings.append(
                    f"skipped merge-joined local branch {branch} (not a "
                    f"first-parent descendant of {target_sha[:12]})"
                )
                continue
            if chain:
                named_chains.append((branch, chain))
        maximal = _maximal_chains(named_chains)
        if not maximal:
            selected_shas = ()
        elif len(maximal) == 1:
            selected_shas = maximal[0][1]
        else:
            branch_names = ", ".join(sorted(name for name, _ in maximal))
            warnings.append(
                f"multiple diverging local branches contain {target_sha[:12]} "
                f"({branch_names}); keeping only the shared prefix "
                "(pass --chain-tip to select one)"
            )
            selected_shas = _common_prefix(tuple(chain for _, chain in maximal))

    if len(selected_shas) > max_descendants:
        warnings.append(
            f"local descendant chain truncated from {len(selected_shas)} to "
            f"{max_descendants}"
        )
        capped_shas = selected_shas[:max_descendants]
    else:
        capped_shas = selected_shas

    entries = _load_git_entries(repo_root, capped_shas, timeout)
    return (
        target_sha,
        target_change_id,
        _DiscoveryOutcome(entries=entries, warnings=tuple(warnings)),
    )


def _parse_jj_files(lines: Collection[str]) -> Sequence[_FileChange]:
    changes = []
    for line in lines:
        if not line:
            continue
        parts = line.split("\t", 2)
        if len(parts) < 3:
            continue
        status_code, src, dst = parts
        old_path = (
            src if status_code in ("R", "C") and src and src != dst else None
        )
        changes.append(
            _FileChange(path=dst, old_path=old_path, status=status_code)
        )
    return tuple(changes)


def _load_jj_entries(
    repo_root: pathlib.Path, shas: Sequence[str], timeout: float
) -> Sequence[_ChainEntry]:
    if not shas:
        return ()
    output = _jj_log(
        repo_root,
        " | ".join(shas),
        _JJ_BATCH_TEMPLATE,
        timeout,
        reversed_order=False,
    )
    entries_by_sha: dict[str, _ChainEntry] = {}
    for record in output.split("\x1e"):
        if not record:
            continue
        fields = record.split("\x1f", 3)
        if len(fields) < 4:
            continue
        sha = fields[0].strip()
        subject = fields[1].strip()
        cid = _last_non_empty_line(fields[2])
        files = _parse_jj_files(fields[3].splitlines())
        if not files:
            continue
        entries_by_sha[sha] = _ChainEntry(
            source="local",
            entry_id=f"local:{sha[:12]}",
            sha=sha,
            change_number=None,
            revision=None,
            change_id=cid,
            status="LOCAL",
            work_in_progress=False,
            stale=False,
            subject=subject,
            files=files,
        )
    return tuple(entries_by_sha[sha] for sha in shas if sha in entries_by_sha)


def _discover_jj_descendants(
    repo_root: pathlib.Path,
    rev: str,
    chain_tip: str | None,
    max_descendants: int,
    timeout: float,
) -> tuple[str, str | None, _DiscoveryOutcome]:
    target_sha, target_change_id = _resolve_target_meta(
        repo_root, "jj", rev, timeout
    )
    warnings: list[str] = []

    if chain_tip is not None:
        heads = (chain_tip,)
    else:
        in_immutable = _jj_log(
            repo_root,
            f"(immutable() | ::present(main@origin)) & {target_sha}",
            "commit_id",
            timeout,
            reversed_order=False,
        ).strip()
        in_git_upstream = (repo_root / ".git").exists() and any(
            _is_git_ancestor(repo_root, target_sha, ref, timeout)
            for ref in _UPSTREAM_REFS
        )
        if in_immutable or in_git_upstream:
            return (
                target_sha,
                target_change_id,
                _DiscoveryOutcome(entries=(), warnings=()),
            )
        heads_out = _jj_log(
            repo_root,
            f"heads((mutable() & ({target_sha}::)) ~ (empty() & @))",
            'commit_id ++ "\\n"',
            timeout,
            reversed_order=False,
        )
        heads = tuple(
            h for h in heads_out.splitlines() if h and h != target_sha
        )

    if not heads:
        return (
            target_sha,
            target_change_id,
            _DiscoveryOutcome(entries=(), warnings=()),
        )

    chains = []
    for head in heads:
        ids_out = _jj_log(
            repo_root,
            f"({target_sha}::{head}) ~ {target_sha} ~ (empty() & @)",
            'commit_id ++ "\\n"',
            timeout,
            reversed_order=True,
        )
        chain = tuple(line for line in ids_out.splitlines() if line)
        if chain:
            chains.append(chain)

    if not chains:
        if chain_tip is not None:
            warnings.append(
                f"--chain-tip {chain_tip!r} has no descendants after {target_sha[:12]}"
            )
        return (
            target_sha,
            target_change_id,
            _DiscoveryOutcome(entries=(), warnings=tuple(warnings)),
        )

    if len(chains) == 1:
        selected_shas = chains[0]
    else:
        head_labels = ", ".join(h[:12] for h in heads)
        warnings.append(
            f"multiple diverging jj heads descend from {target_sha[:12]} "
            f"({head_labels}); keeping only the shared prefix "
            "(pass --chain-tip to select one)"
        )
        selected_shas = _common_prefix(chains)

    if len(selected_shas) > max_descendants:
        warnings.append(
            f"local jj descendant chain truncated from {len(selected_shas)} to "
            f"{max_descendants}"
        )
        capped_shas = selected_shas[:max_descendants]
    else:
        capped_shas = selected_shas

    entries = _load_jj_entries(repo_root, capped_shas, timeout)
    return (
        target_sha,
        target_change_id,
        _DiscoveryOutcome(entries=entries, warnings=tuple(warnings)),
    )


def _normalize_gerrit_host(raw_url: str) -> str | None:
    cleaned = raw_url.strip()
    if not cleaned:
        return None
    if cleaned.startswith(("sso://", "rpc://")):
        host_part = cleaned.split("://", 1)[1].split("/", 1)[0]
        if not host_part:
            return None
        if "." not in host_part:
            hostname = f"{host_part}.googlesource.com"
        else:
            hostname = host_part
    else:
        normalized_scheme = cleaned.replace(
            "persistent-https://", "https://", 1
        )
        if "://" not in normalized_scheme:
            normalized_scheme = f"https://{normalized_scheme}"
        parsed = urllib.parse.urlparse(normalized_scheme)
        if not parsed.hostname:
            return None
        hostname = parsed.hostname
    if hostname.endswith(".git.corp.google.com"):
        hostname = (
            hostname[: -len(".git.corp.google.com")] + ".googlesource.com"
        )
    if hostname.endswith(".googlesource.com"):
        first, rest = hostname.split(".", 1)
        if not first.endswith("-review"):
            hostname = f"{first}-review.{rest}"
    return f"https://{hostname}"


def _project_from_remote_url(raw_url: str) -> str | None:
    cleaned = raw_url.strip()
    if not cleaned:
        return None
    if cleaned.startswith(("sso://", "rpc://")):
        parts = cleaned.split("://", 1)[1].split("/", 1)
        raw_path = parts[1] if len(parts) == 2 else ""
    else:
        parsed = urllib.parse.urlparse(
            cleaned.replace("persistent-https://", "https://", 1)
        )
        raw_path = parsed.path
    project = raw_path.lstrip("/")
    if project.startswith("a/"):
        project = project[2:]
    if project.endswith(".git"):
        project = project[: -len(".git")]
    return project if project else None


def _remote_origin_url(repo_root: pathlib.Path, timeout: float) -> str | None:
    try:
        raw = _run_command(
            ("git", "config", "--get", "remote.origin.url"), repo_root, timeout
        ).strip()
    except _CommandError:
        return None
    return raw if raw else None


def _strip_xssi(text: str) -> str:
    if text.startswith(_XSSI_PREFIX):
        return text.split("\n", 1)[1] if "\n" in text else ""
    return text


def _is_gob_host(host: str) -> bool:
    cleaned = host.strip()
    if not cleaned:
        return False
    parsed = urllib.parse.urlparse(
        cleaned if "://" in cleaned else f"https://{cleaned}"
    )
    hostname = (parsed.hostname or "").rstrip(".").lower()
    return any(
        hostname.endswith(suffix) and len(hostname) > len(suffix)
        for suffix in _GOB_HOST_SUFFIXES
    )


def _sanitize_transport_error(text: str) -> str:
    return _AGENT_HALT_SUFFIX_RE.sub("", text).strip()


def _truncate_error_detail(text: str) -> str:
    if len(text) <= _MAX_ERROR_DETAIL_CHARS:
        return text
    head_len = _MAX_ERROR_DETAIL_CHARS // 2
    tail_len = _MAX_ERROR_DETAIL_CHARS - head_len - 3
    return f"{text[:head_len]}...{text[-tail_len:]}"


def _command_error_raw_detail(err: _CommandError) -> str:
    cause = err.__cause__
    if isinstance(cause, subprocess.CalledProcessError):
        raw = cause.stderr or cause.stdout or ""
        if isinstance(raw, bytes):
            return raw.decode("utf-8", errors="replace").strip()
        return str(raw).strip()
    return str(err)


def _is_authenticated_http_404(transport: str, err: _CommandError) -> bool:
    detail = _command_error_raw_detail(err)
    if transport == "rpcget":
        return _RPCGET_HTTP_404_RE.search(detail) is not None
    if transport == "gob-curl":
        return _CURL_HTTP_404_RE.search(detail) is not None
    return False


def _format_transport_error(transport: str, err: _CommandError) -> str:
    cause = err.__cause__
    if isinstance(cause, subprocess.CalledProcessError):
        detail = _truncate_error_detail(
            _sanitize_transport_error(_command_error_raw_detail(err))
        )
        if detail:
            return f"{transport} (exit {cause.returncode}): {detail}"
        return f"{transport} (exit {cause.returncode})"
    return f"{transport}: {_sanitize_transport_error(str(err))}"


def _build_gerrit_transport_cmd(
    transport: str, binary: str, base: str, path: str, timeout: float
) -> Sequence[str]:
    match transport:
        case "rpcget":
            return (
                binary,
                "--blade_service=gerrit",
                "--add_x_gfe_ssl",
                f"--deadline={timeout:g}",
                f"{base}/a{path}",
            )
        case "gob-curl":
            return (
                binary,
                "--silent",
                "--show-error",
                "--fail",
                f"{base}/a{path}",
            )
        case "curl":
            return (
                binary,
                "--silent",
                "--show-error",
                "--fail",
                f"{base}{path}",
            )
        case _:
            raise AssertionError(f"unsupported Gerrit transport: {transport}")


def _gerrit_get_json(
    host: str,
    path: str,
    cwd: pathlib.Path,
    timeout: float,
    skip_transports: set[str] | None = None,
) -> Any:
    base = host.rstrip("/")
    candidates = _GOB_TRANSPORTS if _is_gob_host(base) else _NON_GOB_TRANSPORTS
    errors: list[str] = []
    failed_transports: list[str] = []

    for transport in candidates:
        if skip_transports is not None and transport in skip_transports:
            continue
        binary = shutil.which(transport)
        if binary is None:
            continue
        cmd = _build_gerrit_transport_cmd(
            transport, binary, base, path, timeout
        )
        try:
            raw = _run_command(cmd, cwd, timeout)
        except _CommandError as err:
            errors.append(_format_transport_error(transport, err))
            if _is_authenticated_http_404(transport, err):
                raise _GerritError("; ".join(errors)) from err
            failed_transports.append(transport)
            continue
        try:
            parsed = json.loads(_strip_xssi(raw))
        except json.JSONDecodeError as err:
            if not raw.strip():
                errors.append(
                    f"{transport}: invalid JSON from Gerrit {path} "
                    f"(empty response, possible auth redirect): {err}"
                )
            else:
                errors.append(
                    f"{transport}: invalid JSON from Gerrit {path}: {err}"
                )
            failed_transports.append(transport)
            continue
        if skip_transports is not None and failed_transports:
            skip_transports.update(failed_transports)
        return parsed

    if not errors:
        expected = ", ".join(candidates)
        raise _GerritError(
            f"no Gerrit transport available on PATH (checked: {expected})"
        )
    raise _GerritError("; ".join(errors))


def _commit_sha(entry: Mapping[str, Any]) -> str | None:
    commit = entry.get("commit")
    if isinstance(commit, Mapping) and isinstance(
        sha := commit.get("commit"), str
    ):
        return sha
    return None


def _commit_parents(entry: Mapping[str, Any]) -> Sequence[str]:
    commit = entry.get("commit")
    if not isinstance(commit, Mapping):
        return ()
    parents = commit.get("parents")
    if not isinstance(parents, list):
        return ()
    return tuple(
        p["commit"]
        for p in parents
        if isinstance(p, Mapping) and isinstance(p.get("commit"), str)
    )


def _check_gerrit_status(
    status: str, target_status: str, label: str
) -> tuple[bool, str | None]:
    if status == "ABANDONED":
        return False, None
    if status not in ("NEW", "MERGED"):
        return False, f"skipped Gerrit change {label} with status {status}"
    if target_status == "NEW" and status == "MERGED":
        return (
            False,
            f"skipped MERGED Gerrit change {label} above open target",
        )
    return True, None


def _find_gerrit_target_idx(
    raw_changes: Sequence[Any],
    target_change: int | None,
    target_change_id: str | None,
    target_sha: str | None,
) -> int | None:
    if target_change is not None:
        return next(
            (
                idx
                for idx, entry in enumerate(raw_changes)
                if isinstance(entry, Mapping)
                and entry.get("_change_number") == target_change
            ),
            None,
        )
    if target_change_id is not None:
        return next(
            (
                idx
                for idx, entry in enumerate(raw_changes)
                if isinstance(entry, Mapping)
                and entry.get("change_id") == target_change_id
            ),
            None,
        )
    if target_sha is not None:
        return next(
            (
                idx
                for idx, entry in enumerate(raw_changes)
                if isinstance(entry, Mapping)
                and _commit_sha(entry) == target_sha
            ),
            None,
        )
    return None


def _select_gerrit_descendants(
    related_payload: Mapping[str, Any],
    target_change: int | None,
    target_change_id: str | None,
    target_sha: str | None,
) -> tuple[Sequence[Mapping[str, Any]], Sequence[str], str]:
    if "changes" in related_payload:
        raw_changes = related_payload["changes"]
    else:
        raw_changes = related_payload.get("relation_chain")
    if not isinstance(raw_changes, list) or not raw_changes:
        return (), (), "NEW"

    target_idx = _find_gerrit_target_idx(
        raw_changes, target_change, target_change_id, target_sha
    )
    if target_idx is None:
        return (
            (),
            ("target change not found in Gerrit related response",),
            "NEW",
        )

    target_entry = raw_changes[target_idx]
    target_status = str(target_entry.get("status", "NEW")).upper()
    target_commit = _commit_sha(target_entry)
    kept_commits = {target_commit} if target_commit is not None else set()
    parent_to_child: dict[str, int] = {}
    forked_parents: set[str] = set()
    selected: list[Mapping[str, Any]] = []
    warnings: list[str] = []

    # Gerrit returns newest descendant first and oldest ancestor last.
    for entry in reversed(raw_changes[:target_idx]):
        if not isinstance(entry, Mapping):
            continue
        change_num = entry.get("_change_number")
        label = str(change_num) if change_num is not None else "unknown"
        status = str(entry.get("status", "NEW")).upper()
        sha = _commit_sha(entry)
        parents = _commit_parents(entry)

        keep_status, status_warn = _check_gerrit_status(
            status, target_status, label
        )
        if not keep_status:
            if status_warn is not None:
                warnings.append(status_warn)
            continue

        first_parent = parents[0] if parents else None
        if first_parent is not None and first_parent in forked_parents:
            warnings.append(
                f"skipped Gerrit change {label} descending from forked parent "
                f"{first_parent[:12]}"
            )
            continue

        if (
            target_commit is not None
            and first_parent is not None
            and first_parent not in kept_commits
        ):
            warnings.append(
                f"skipped disconnected/forked Gerrit change {label}"
            )
            continue

        if (
            first_parent is not None
            and first_parent in kept_commits
            and first_parent in parent_to_child
        ):
            fork_idx = parent_to_child[first_parent]
            forked_parents.add(first_parent)
            warnings.append(
                f"Gerrit relation chain forks after {first_parent[:12]} "
                f"(including change {label}); keeping only entries before the "
                "fork"
            )
            selected = selected[:fork_idx]
            kept_commits = (
                {target_commit} if target_commit is not None else set()
            )
            parent_to_child = {}
            for idx, kept_entry in enumerate(selected):
                kept_parents = _commit_parents(kept_entry)
                if kept_parents:
                    parent_to_child[kept_parents[0]] = idx
                if (kept_sha := _commit_sha(kept_entry)) is not None:
                    kept_commits.add(kept_sha)
            continue

        if first_parent is not None:
            parent_to_child[first_parent] = len(selected)
        if sha is not None:
            kept_commits.add(sha)
        selected.append(entry)

    return tuple(selected), tuple(warnings), target_status


def _discover_gerrit_descendants(
    host: str,
    project: str | None,
    branch: str,
    target_change: str | None,
    target_patchset: str | None,
    target_change_id: str | None,
    target_sha: str | None,
    related_json: pathlib.Path | None,
    max_descendants: int,
    cwd: pathlib.Path,
    timeout: float,
) -> _DiscoveryOutcome:
    skip_transports: set[str] = set()
    target_change_int = (
        int(target_change)
        if target_change is not None and target_change.isdigit()
        else None
    )
    if related_json is not None:
        raw_text = related_json.read_text(encoding="utf-8")
        related_payload = json.loads(_strip_xssi(raw_text))
    else:
        if target_change is not None:
            change_key = urllib.parse.quote(target_change, safe="")
        elif target_change_id is not None and project is not None:
            triplet = f"{project}~{branch}~{target_change_id}"
            change_key = urllib.parse.quote(triplet, safe="")
        elif target_change_id is not None:
            change_key = urllib.parse.quote(target_change_id, safe="")
        else:
            return _DiscoveryOutcome(entries=(), warnings=())
        rev_key = target_patchset if target_patchset is not None else "current"
        related_payload = _gerrit_get_json(
            host,
            f"/changes/{change_key}/revisions/{urllib.parse.quote(rev_key, safe='')}/related",
            cwd,
            timeout,
            skip_transports,
        )

    if not isinstance(related_payload, Mapping):
        raise _GerritError("unexpected non-object Gerrit related payload")

    selected, select_warnings, target_status = _select_gerrit_descendants(
        related_payload, target_change_int, target_change_id, target_sha
    )
    warnings = list(select_warnings)
    if len(selected) > max_descendants:
        warnings.append(
            f"Gerrit descendant chain truncated from {len(selected)} to "
            f"{max_descendants}"
        )
        capped = selected[:max_descendants]
    else:
        capped = selected

    numbers = tuple(
        int(entry["_change_number"])
        for entry in capped
        if isinstance(entry.get("_change_number"), int)
    )
    details_by_num: dict[int, Mapping[str, Any]] = {}
    if numbers and host:
        query = "+OR+".join(f"change:{num}" for num in numbers)
        batch = _gerrit_get_json(
            host,
            f"/changes/?q={query}&o=CURRENT_REVISION&o=CURRENT_FILES"
            "&o=CURRENT_COMMIT",
            cwd,
            timeout,
            skip_transports,
        )
        if isinstance(batch, list):
            for info in batch:
                if isinstance(info, Mapping) and isinstance(
                    info.get("_number"), int
                ):
                    details_by_num[info["_number"]] = info
        else:
            warnings.append(
                "unexpected non-list Gerrit batch metadata response"
            )
    elif numbers and not host:
        warnings.append(
            "no Gerrit host resolved; skipped fetching file lists and WIP "
            "status for --related-json entries"
        )

    entries = []
    for idx, entry in enumerate(capped):
        num = entry.get("_change_number")
        if not isinstance(num, int):
            continue
        rel_rev = entry.get("_revision_number")
        cur_rev_hint = entry.get("_current_revision_number")
        stale = (
            rel_rev is not None
            and cur_rev_hint is not None
            and rel_rev != cur_rev_hint
        )
        info: Mapping[str, Any]
        if num in details_by_num:
            info = details_by_num[num]
        else:
            if host:
                warnings.append(
                    f"Gerrit batch metadata omitted change {num}; marking "
                    "entry stale"
                )
                stale = True
            info = {}
        cur_sha = info.get("current_revision")
        revisions = info.get("revisions")
        rev_info: Mapping[str, Any]
        if isinstance(revisions, Mapping) and isinstance(cur_sha, str):
            raw_rev = revisions.get(cur_sha)
            rev_info = raw_rev if isinstance(raw_rev, Mapping) else {}
        else:
            rev_info = {}
        rev_num = (
            rev_info.get("_number")
            if isinstance(rev_info.get("_number"), int)
            else cur_rev_hint
        )
        if rel_rev is not None and rev_num is not None and rel_rev != rev_num:
            stale = True
        status = str(info.get("status", entry.get("status", "NEW"))).upper()
        keep_status, status_warn = _check_gerrit_status(
            status, target_status, str(num)
        )
        if not keep_status:
            if status_warn is not None:
                warnings.append(status_warn)
            remaining_nums = tuple(
                str(later["_change_number"])
                for later in capped[idx + 1 :]
                if isinstance(later.get("_change_number"), int)
            )
            if remaining_nums:
                warnings.append(
                    f"skipped descendant Gerrit change(s) "
                    f"{', '.join(remaining_nums)} after dropping change {num} "
                    f"(status {status})"
                )
            break
        if stale and (not host or num in details_by_num):
            warnings.append(
                f"Gerrit change {num} is stale (relation rev {rel_rev} != "
                f"current rev {rev_num})"
            )
        commit_info = (
            rev_info.get("commit")
            if isinstance(rev_info.get("commit"), Mapping)
            else entry.get("commit")
        )
        subject = (
            str(commit_info.get("subject", "")).strip()
            if isinstance(commit_info, Mapping)
            else ""
        )
        raw_files = rev_info.get("files")
        files = []
        if isinstance(raw_files, Mapping):
            for fpath, meta in sorted(raw_files.items()):
                if fpath in _SPECIAL_GERRIT_FILES or not isinstance(
                    meta, Mapping
                ):
                    continue
                old_path = (
                    meta["old_path"]
                    if isinstance(meta.get("old_path"), str)
                    else None
                )
                files.append(
                    _FileChange(
                        path=fpath,
                        old_path=old_path,
                        status=str(meta.get("status", "M")),
                    )
                )
        cid = info.get("change_id") or entry.get("change_id")
        entries.append(
            _ChainEntry(
                source="gerrit",
                entry_id=f"gerrit:{num}",
                sha=cur_sha if isinstance(cur_sha, str) else _commit_sha(entry),
                change_number=num,
                revision=int(rev_num) if isinstance(rev_num, int) else None,
                change_id=str(cid) if isinstance(cid, str) else None,
                status=status,
                work_in_progress=bool(info.get("work_in_progress", False)),
                stale=stale,
                subject=subject,
                files=tuple(files),
            )
        )
    return _DiscoveryOutcome(entries=tuple(entries), warnings=tuple(warnings))


def _merge_entries(
    local_entries: Sequence[_ChainEntry],
    gerrit_entries: Sequence[_ChainEntry],
) -> Sequence[_ChainEntry]:
    seen_change_ids = {
        entry.change_id
        for entry in local_entries
        if entry.change_id is not None
    }
    merged = list(local_entries)
    for entry in gerrit_entries:
        if entry.change_id is not None and entry.change_id in seen_change_ids:
            continue
        merged.append(entry)
    return tuple(merged)


def _render_gerrit_diff(
    path: str, old_path: str | None, diff_info: Mapping[str, Any]
) -> str:
    src = old_path if old_path is not None else path
    header = [f"--- a/{src}", f"+++ b/{path}"]
    if diff_info.get("binary"):
        return "\n".join((*header, "Binary file differs")) + "\n"
    content = diff_info.get("content")
    if not isinstance(content, list):
        return ""

    out_lines = list(header)
    a_line = 1
    b_line = 1
    hunk_a_start = 1
    hunk_b_start = 1
    hunk_a_count = 0
    hunk_b_count = 0
    hunk_body: list[str] = []

    def _flush():
        nonlocal hunk_body, hunk_a_count, hunk_b_count
        if not hunk_body:
            return
        out_lines.append(
            f"@@ -{hunk_a_start},{hunk_a_count} +{hunk_b_start},{hunk_b_count} @@"
        )
        out_lines.extend(hunk_body)
        hunk_body = []
        hunk_a_count = 0
        hunk_b_count = 0

    for chunk in content:
        if not isinstance(chunk, Mapping):
            continue
        if isinstance(chunk.get("skip"), int):
            _flush()
            skip = chunk["skip"]
            a_line += skip
            b_line += skip
            continue
        if not hunk_body:
            hunk_a_start = a_line
            hunk_b_start = b_line
        if isinstance(chunk.get("ab"), list):
            for line in chunk["ab"]:
                hunk_body.append(f" {line}")
            count = len(chunk["ab"])
            a_line += count
            b_line += count
            hunk_a_count += count
            hunk_b_count += count
            continue
        if isinstance(chunk.get("a"), list):
            for line in chunk["a"]:
                hunk_body.append(f"-{line}")
            count = len(chunk["a"])
            a_line += count
            hunk_a_count += count
        if isinstance(chunk.get("b"), list):
            for line in chunk["b"]:
                hunk_body.append(f"+{line}")
            count = len(chunk["b"])
            b_line += count
            hunk_b_count += count
    _flush()
    return "\n".join(out_lines) + "\n"


def _truncate_utf8(text: str, max_bytes: int) -> tuple[str, bool, int]:
    encoded = text.encode("utf-8")
    if len(encoded) <= max_bytes:
        return text, False, len(encoded)
    clipped = encoded[:max_bytes].decode("utf-8", errors="ignore")
    return clipped, True, len(clipped.encode("utf-8"))


def _git_symbol_matches(
    repo_root: pathlib.Path,
    local_shas: Sequence[str],
    symbols: Sequence[str],
    timeout: float,
) -> Mapping[str, Set[str]]:
    matches: dict[str, set[str]] = {}
    if not local_shas or not symbols:
        return matches
    for symbol in symbols:
        output = _run_command(
            (
                "git",
                "log",
                "--no-walk=unsorted",
                "-M",
                "--format=%x1e%H",
                "--name-only",
                "-S",
                symbol,
                *local_shas,
            ),
            repo_root,
            timeout,
        )
        for block in output.split("\x1e"):
            lines = [line for line in block.splitlines() if line]
            if len(lines) < 2:
                continue
            sha = lines[0]
            matches.setdefault(sha, set()).update(lines[1:])
    return matches


def _fetch_single_diff(
    entry: Mapping[str, Any],
    path: str,
    old_path: str | None,
    vcs: str,
    repo_root: pathlib.Path,
    host: str | None,
    timeout: float,
    skip_transports: set[str],
) -> str:
    if entry["source"] == "local":
        sha = str(entry["sha"])
        if vcs == "jj":
            pathspecs = (
                (_jj_quote_root_file(old_path), _jj_quote_root_file(path))
                if old_path is not None
                else (_jj_quote_root_file(path),)
            )
            return _run_command(
                (
                    "jj",
                    "diff",
                    "--ignore-working-copy",
                    "--git",
                    "--no-pager",
                    "--color=never",
                    "-r",
                    sha,
                    *pathspecs,
                ),
                repo_root,
                timeout,
            )
        pathspecs = (old_path, path) if old_path is not None else (path,)
        return _run_command(
            ("git", "show", "--format=", "-M", sha, "--", *pathspecs),
            repo_root,
            timeout,
        )
    if host is None:
        raise _GerritError("index is missing gerrit host")
    change_num = entry["change_number"]
    revision = entry["revision"]
    encoded_path = urllib.parse.quote(path, safe="")
    diff_info = _gerrit_get_json(
        host,
        f"/changes/{change_num}/revisions/{revision}/files/{encoded_path}/diff"
        "?context=3",
        repo_root,
        timeout,
        skip_transports,
    )
    if not isinstance(diff_info, Mapping):
        raise _GerritError(f"unexpected diff payload for {change_num}:{path}")
    return _render_gerrit_diff(path, old_path, diff_info)


def _run_discover(args: argparse.Namespace):
    repo_root = pathlib.Path(args.repo_root).resolve()
    vcs = _detect_vcs(repo_root, args.vcs)
    warnings: list[str] = []
    local_entries: Sequence[_ChainEntry] = ()
    target_sha: str | None = None
    target_change_id: str | None = args.change_id

    if args.source in ("auto", "local"):
        try:
            if vcs == "jj":
                target_sha, detected_cid, outcome = _discover_jj_descendants(
                    repo_root,
                    args.rev,
                    args.chain_tip,
                    args.max_descendants,
                    args.timeout,
                )
            else:
                target_sha, detected_cid, outcome = _discover_git_descendants(
                    repo_root,
                    args.rev,
                    args.chain_tip,
                    args.max_descendants,
                    args.timeout,
                )
            if target_change_id is None:
                target_change_id = detected_cid
            local_entries = outcome.entries
            warnings.extend(outcome.warnings)
        except _CommandError as err:
            warnings.append(f"local discovery failed: {err}")
    else:
        try:
            target_sha, detected_cid = _resolve_target_meta(
                repo_root, vcs, args.rev, args.timeout
            )
            if target_change_id is None:
                target_change_id = detected_cid
        except _CommandError as err:
            warnings.append(f"failed to resolve target revision: {err}")

    remote_url = _remote_origin_url(repo_root, args.timeout)
    host = (
        _normalize_gerrit_host(args.host)
        if args.host is not None
        else (
            _normalize_gerrit_host(remote_url)
            if remote_url is not None
            else None
        )
    )
    project = (
        args.project
        if args.project is not None
        else (
            _project_from_remote_url(remote_url)
            if remote_url is not None
            else None
        )
    )

    gerrit_entries: Sequence[_ChainEntry] = ()
    should_query_gerrit = args.source in ("auto", "gerrit") and (
        args.change is not None
        or args.related_json is not None
        or target_change_id is not None
    )
    if should_query_gerrit:
        if host is None and args.related_json is None:
            warnings.append(
                "could not resolve Gerrit host from --host or remote.origin.url"
            )
        else:
            related_path = (
                pathlib.Path(args.related_json)
                if args.related_json is not None
                else None
            )
            try:
                gerrit_outcome = _discover_gerrit_descendants(
                    host or "",
                    project,
                    args.branch,
                    args.change,
                    args.patchset,
                    target_change_id,
                    target_sha,
                    related_path,
                    args.max_descendants,
                    repo_root,
                    args.timeout,
                )
                gerrit_entries = gerrit_outcome.entries
                warnings.extend(gerrit_outcome.warnings)
            except (_GerritError, OSError, json.JSONDecodeError) as err:
                warnings.append(f"Gerrit discovery failed: {err}")

    merged = _merge_entries(local_entries, gerrit_entries)
    local_count = sum(1 for entry in merged if entry.source == "local")
    gerrit_count = sum(1 for entry in merged if entry.source == "gerrit")
    payload = {
        "repo_root": str(repo_root),
        "vcs": vcs,
        "target_rev": args.rev,
        "target_sha": target_sha,
        "target_change_id": target_change_id,
        "host": host,
        "project": project,
        "status": "partial" if warnings else "clean",
        "warnings": warnings,
        "entries": tuple(entry.to_dict() for entry in merged),
    }
    out_path = pathlib.Path(args.out)
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")

    summary = {
        "descendants": len(merged),
        "local": local_count,
        "gerrit": gerrit_count,
        "status": payload["status"],
        "warnings": len(warnings),
        "out": str(out_path),
    }
    print(json.dumps(summary))


def _run_fetch_diffs(args: argparse.Namespace):
    index = typing.cast(
        Mapping[str, Any],
        json.loads(pathlib.Path(args.index).read_text(encoding="utf-8")),
    )
    repo_root = pathlib.Path(args.repo_root).resolve()
    vcs = _detect_vcs(repo_root, args.vcs or index.get("vcs"))
    host = index.get("host")
    tracked_files = set(_split_csv(args.files))
    requested_symbols = _split_csv(args.symbols)
    entries = index.get("entries") or ()

    warnings: list[str] = []
    active_entries = tuple(entry for entry in entries if not entry.get("stale"))
    local_shas = tuple(
        entry["sha"]
        for entry in active_entries
        if entry["source"] == "local" and entry.get("sha")
    )
    sym_matches_by_sha: Mapping[str, Set[str]] = {}
    if requested_symbols:
        if any(entry["source"] == "gerrit" for entry in active_entries) or (
            bool(local_shas) and vcs != "git"
        ):
            warnings.append(
                "--symbols only searches local Git commits; pass candidate "
                "file paths via --files for jj and Gerrit entries"
            )
        if local_shas and vcs == "git":
            try:
                sym_matches_by_sha = _git_symbol_matches(
                    repo_root, local_shas, requested_symbols, args.timeout
                )
            except _CommandError as err:
                warnings.append(f"symbol lookup failed: {err}")

    out_dir = pathlib.Path(args.out_dir)
    out_dir.mkdir(parents=True, exist_ok=True)
    remaining = args.max_total_bytes
    total_bytes = 0
    fetched = []
    truncated_files = []
    skipped_entries = []
    errors = []
    skip_transports: set[str] = set()

    for entry in entries:
        entry_id = entry["id"]
        if entry.get("stale"):
            skipped_entries.append({"id": entry_id, "reason": "stale_patchset"})
            warnings.append(
                f"skipped stale entry {entry_id} (patchset out of date)"
            )
            continue

        matched_files = []
        seen_paths: set[str] = set()
        newly_tracked: set[str] = set()
        sym_paths = (
            sym_matches_by_sha.get(entry["sha"], frozenset())
            if entry["source"] == "local" and entry.get("sha")
            else frozenset()
        )
        for fc in entry.get("files") or ():
            fpath = fc["path"]
            old_path = fc.get("old_path")
            in_files = fpath in tracked_files or (
                old_path is not None and old_path in tracked_files
            )
            in_syms = fpath in sym_paths
            if (in_files or in_syms) and fpath not in seen_paths:
                seen_paths.add(fpath)
                matched_files.append((fpath, old_path))
                if old_path is not None:
                    newly_tracked.add(fpath)
        tracked_files.update(newly_tracked)
        if not matched_files:
            continue

        chunks = []
        fetched_paths = []
        for fpath, old_path in matched_files:
            if remaining <= 0:
                truncated_files.append(
                    {"id": entry_id, "path": fpath, "reason": "total_byte_cap"}
                )
                continue
            try:
                raw_diff = _fetch_single_diff(
                    entry,
                    fpath,
                    old_path,
                    vcs,
                    repo_root,
                    host,
                    args.timeout,
                    skip_transports,
                )
            except (_CommandError, _GerritError) as err:
                errors.append(
                    {"id": entry_id, "path": fpath, "error": str(err)}
                )
                continue
            sanitized = _escape_untrusted_text(raw_diff)
            budget = min(args.max_file_bytes, remaining)
            clipped, was_truncated, byte_len = _truncate_utf8(sanitized, budget)
            remaining -= byte_len
            if was_truncated:
                truncated_files.append(
                    {"id": entry_id, "path": fpath, "reason": "byte_cap"}
                )
                clipped += "\n... (truncated) ...\n"
            chunks.append(clipped)
            fetched_paths.append(fpath)

        if not chunks:
            continue
        subject = _escape_untrusted_text(str(entry.get("subject", "")))
        wip = "true" if entry.get("work_in_progress") else "false"
        diff_path = out_dir / f"{_safe_filename(entry_id)}.diff"
        wrapped = (
            f'<untrusted_chain_data id="{entry_id}" source="{entry["source"]}" '
            f'status="{entry["status"]}" wip="{wip}">\n'
            f"Subject: {subject}\n\n"
            + "\n".join(chunks)
            + f"\n{_UNTRUSTED_CLOSE_TAG}\n"
        )
        diff_path.write_text(wrapped, encoding="utf-8")
        entry_bytes = len(wrapped.encode("utf-8"))
        total_bytes += entry_bytes
        fetched.append(
            {
                "id": entry_id,
                "diff_path": str(diff_path),
                "files": fetched_paths,
                "bytes": entry_bytes,
                "work_in_progress": bool(entry.get("work_in_progress", False)),
            }
        )

    manifest = {
        "entries_fetched": len(fetched),
        "total_bytes": total_bytes,
        "fetched": fetched,
        "truncated_files": truncated_files,
        "skipped_entries": skipped_entries,
        "errors": errors,
        "warnings": warnings,
    }
    manifest_path = out_dir / "manifest.json"
    manifest_path.write_text(
        json.dumps(manifest, indent=2) + "\n", encoding="utf-8"
    )
    summary = {
        "entries_fetched": len(fetched),
        "total_bytes": total_bytes,
        "truncated": len(truncated_files),
        "errors": len(errors),
        "manifest": str(manifest_path),
    }
    print(json.dumps(summary))


def _build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Discover descendant commits/CLs and fetch targeted diffs."
    )
    sub = parser.add_subparsers(dest="command", required=True)

    disc = sub.add_parser("discover", help="Discover later commits/CLs.")
    disc.add_argument("--repo-root", required=True)
    disc.add_argument("--rev", required=True)
    disc.add_argument("--vcs", choices=("git", "jj"))
    disc.add_argument(
        "--source", choices=("auto", "local", "gerrit"), default="auto"
    )
    disc.add_argument("--change")
    disc.add_argument("--change-id")
    disc.add_argument("--patchset")
    disc.add_argument("--host")
    disc.add_argument("--project")
    disc.add_argument("--branch", default="main")
    disc.add_argument("--chain-tip")
    disc.add_argument("--related-json")
    disc.add_argument(
        "--max-descendants",
        type=_non_negative_int,
        default=_DEFAULT_MAX_DESCENDANTS,
    )
    disc.add_argument("--timeout", type=float, default=_DEFAULT_TIMEOUT_SECS)
    disc.add_argument("--out", required=True)

    fetch = sub.add_parser("fetch-diffs", help="Fetch targeted diffs.")
    fetch.add_argument("--index", required=True)
    fetch.add_argument("--repo-root", required=True)
    fetch.add_argument("--vcs", choices=("git", "jj"))
    fetch.add_argument("--files")
    fetch.add_argument("--symbols")
    fetch.add_argument(
        "--max-file-bytes",
        type=_non_negative_int,
        default=_DEFAULT_MAX_FILE_BYTES,
    )
    fetch.add_argument(
        "--max-total-bytes",
        type=_non_negative_int,
        default=_DEFAULT_MAX_TOTAL_BYTES,
    )
    fetch.add_argument("--timeout", type=float, default=_DEFAULT_TIMEOUT_SECS)
    fetch.add_argument("--out-dir", required=True)
    return parser


def main(argv: Sequence[str] | None = None) -> int:
    args = _build_parser().parse_args(argv)
    match args.command:
        case "discover":
            _run_discover(args)
        case "fetch-diffs":
            _run_fetch_diffs(args)
    return 0


if __name__ == "__main__":
    sys.exit(main())
