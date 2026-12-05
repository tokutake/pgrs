#!/usr/bin/env python3
"""Compare pgrs against a real PostgreSQL server, statement by statement.

Each file in compat/cases/ is run with psql against both servers in a fresh
database, and the psql output of every statement (result tables, command
tags, NOTICE/ERROR text) is compared.

Usage:
    python3 compat/compare.py --pg-port 55433 [--pg-host 127.0.0.1] [--pg-user postgres]
                              [--pgrs-bin target/release/pgrs] [--report compat/REPORT.md]

The reference server must be running already; pgrs is started by the script
(in --memory mode, once per case file). The SQL cases are written for this
project; PostgreSQL's own regression tests are deliberately not used.
"""

import argparse
import os
import re
import socket
import subprocess
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent
CASES = ROOT / "cases"


def parse_cases(path: Path):
    """Return (title, [statement, ...]). A statement ends with ';' at end of line."""
    lines = path.read_text().splitlines()
    title = path.stem
    if lines and lines[0].startswith("--"):
        title = lines[0].lstrip("-").strip()
        lines = lines[1:]
    stmts, cur = [], []
    for line in lines:
        if not cur and (not line.strip() or line.strip().startswith("--")):
            continue
        cur.append(line)
        if line.rstrip().endswith(";"):
            stmts.append("\n".join(cur))
            cur = []
    if cur:
        stmts.append("\n".join(cur))
    return title, stmts


def run_psql_merged(host, port, user, db, stmts):
    script = []
    for i, s in enumerate(stmts):
        script.append(f"\\echo @@@CASE {i}")
        script.append(s)
    script.append("\\echo @@@END")
    proc = subprocess.run(
        ["psql", "-X", "-h", host, "-p", str(port), "-U", user, "-d", db, "-P", "pager=off"],
        input="\n".join(script) + "\n",
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        timeout=120,
    )
    outputs = {}
    cur = None
    buf = []
    for line in proc.stdout.splitlines():
        m = re.match(r"^@@@CASE (\d+)$", line)
        if m or line == "@@@END":
            if cur is not None:
                outputs[cur] = "\n".join(buf).strip("\n")
            cur = int(m.group(1)) if m else None
            buf = []
        elif cur is not None:
            buf.append(line)
    if cur is not None:
        outputs[cur] = "\n".join(buf).strip("\n")
    return [outputs.get(i, "<no output: connection lost?>") for i in range(len(stmts))]


def strip_positions(text):
    """Drop the LINE n: ... / caret lines PostgreSQL adds to some errors."""
    out = []
    lines = text.splitlines()
    i = 0
    while i < len(lines):
        if re.match(r"^LINE \d+: ", lines[i]):
            i += 1
            if i < len(lines) and re.match(r"^\s*\^\s*$", lines[i]):
                i += 1
            continue
        out.append(lines[i])
        i += 1
    return "\n".join(out)


def error_code_line(text):
    return [l for l in text.splitlines() if l.startswith(("ERROR:", "FATAL:"))]


def wait_port(port, timeout=10):
    end = time.time() + timeout
    while time.time() < end:
        try:
            with socket.create_connection(("127.0.0.1", port), timeout=0.5):
                return True
        except OSError:
            time.sleep(0.05)
    return False


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--pg-host", default="127.0.0.1")
    ap.add_argument("--pg-port", type=int, required=True)
    ap.add_argument("--pg-user", default="postgres")
    ap.add_argument("--pgrs-bin", default=str(ROOT.parent / "target" / "release" / "pgrs"))
    ap.add_argument("--report", default=str(ROOT / "REPORT.md"))
    ap.add_argument("--only", help="run only case files whose name contains this")
    ap.add_argument("--cases-dir", default=str(CASES), help="directory of *.sql case files")
    args = ap.parse_args()

    files = sorted(Path(args.cases_dir).glob("*.sql"))
    if args.only:
        files = [f for f in files if args.only in f.name]

    results = []  # (file, title, idx, stmt, pg_out, rs_out)
    for f in files:
        title, stmts = parse_cases(f)
        db = "compat_" + re.sub(r"\W", "_", f.stem)
        admin = ["-h", args.pg_host, "-p", str(args.pg_port), "-U", args.pg_user]
        subprocess.run(["dropdb", *admin, "--if-exists", db], check=True, capture_output=True)
        subprocess.run(["createdb", *admin, db], check=True, capture_output=True)
        pg_out = run_psql_merged(args.pg_host, args.pg_port, args.pg_user, db, stmts)
        subprocess.run(["dropdb", *admin, "--if-exists", db], capture_output=True)

        port = free_port()
        srv = subprocess.Popen([args.pgrs_bin, "--memory", "-p", str(port)], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        try:
            if not wait_port(port):
                sys.exit("pgrs did not start")
            rs_out = run_psql_merged("127.0.0.1", port, "postgres", "postgres", stmts)
        finally:
            srv.kill()
            srv.wait()
        for i, s in enumerate(stmts):
            results.append((f.name, title, i, s, pg_out[i], rs_out[i]))

    write_report(results, args.report)


def classify(pg, rs):
    if pg == rs:
        return "exact"
    if strip_positions(pg) == strip_positions(rs):
        return "position-only"
    return "different"


def write_report(results, path):
    cats = {}
    for r in results:
        cats.setdefault((r[0], r[1]), []).append(r)
    lines = ["# pgrs と PostgreSQL の出力比較", ""]
    ver = subprocess.run(["psql", "--version"], capture_output=True, text=True).stdout.strip()
    lines.append(f"クライアント: {ver}。各文の psql 出力(結果表・コマンドタグ・NOTICE・ERROR)を文字列として比較。")
    lines.append("")
    lines.append("* 完全一致: 出力が1文字も違わない")
    lines.append("* 位置情報のみ差: PostgreSQL がエラーに付ける `LINE n:` とキャレット行を除くと一致")
    lines.append("")
    lines.append("| 分類 | 文の数 | 完全一致 | 位置情報のみ差 | 不一致 | 一致率(完全) | 一致率(位置情報を除く) |")
    lines.append("|---|---:|---:|---:|---:|---:|---:|")

    def row(name, rs):
        n = len(rs)
        c = {"exact": 0, "position-only": 0, "different": 0}
        for r in rs:
            c[classify(r[4], r[5])] += 1
        lines.append(
            f"| {name} | {n} | {c['exact']} | {c['position-only']} | {c['different']} | "
            f"{100 * c['exact'] / n:.1f}% | {100 * (c['exact'] + c['position-only']) / n:.1f}% |"
        )

    existing = []
    for (fname, title), rs in cats.items():
        row(title, rs)
        if not fname.startswith("9"):
            existing.extend(rs)
    if existing:
        row("**既存機能の合計(未実装分類を除く)**", existing)
    row("**全体**", results)
    lines.append("")
    lines.append("## 完全一致しなかった文の詳細")
    for (fname, title), rs in cats.items():
        diffs = [r for r in rs if classify(r[4], r[5]) != "exact"]
        if not diffs:
            continue
        lines.append("")
        lines.append(f"### {title} (`{fname}`)")
        for r in diffs:
            lines.append("")
            kind = "位置情報のみ差" if classify(r[4], r[5]) == "position-only" else "不一致"
            lines.append(f"**#{r[2]}** ({kind}) `{r[3].strip()}`")
            lines.append("")
            lines.append("PostgreSQL:")
            lines.append("```")
            lines.append(r[4] or "(出力なし)")
            lines.append("```")
            lines.append("pgrs:")
            lines.append("```")
            lines.append(r[5] or "(出力なし)")
            lines.append("```")
    Path(path).write_text("\n".join(lines) + "\n")
    print("\n".join(lines[:40]))


if __name__ == "__main__":
    main()
