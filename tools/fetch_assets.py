#!/usr/bin/env python3
"""Download manifest assets to assets/raw/, verifying SHA-256 when recorded.

Stdlib only. There are deliberately NO hardcoded URLs in this script: the
only URLs it ever fetches are the `source_url` values in the manifest CSV,
which the asset owner fills in after verifying each license. Rows whose
source_url is empty or contains PLACEHOLDER are skipped with a warning.

Manifest columns (frozen, see assets/MANIFEST.csv):
  id,type,file,source_url,author,license,license_url,
  attribution_required,modified,used_in
An optional extra `sha256` column is honored if present.

Overwrite policy: an existing destination file is NEVER overwritten when
its hash differs from the manifest sha256 (that is an error). With no
recorded hash an existing file is kept and reported as unverified; pass
--force to re-download in that case only.

Exit code: 0 when every row downloaded / verified / was skipped as a
placeholder, 1 if any row failed (download, hash mismatch, refused
overwrite). See docs/TOOLS.md.
"""

import argparse
import csv
import hashlib
import sys
import urllib.error
import urllib.request
from pathlib import Path

REQUIRED_COLUMNS = [
    "id",
    "type",
    "file",
    "source_url",
    "author",
    "license",
    "license_url",
    "attribution_required",
    "modified",
    "used_in",
]

USER_AGENT = "battle-royale-fetch_assets/1 (stdlib urllib)"


def sha256_of(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for block in iter(lambda: f.read(1024 * 1024), b""):
            h.update(block)
    return h.hexdigest()


def sha256_of_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def is_placeholder(url: str) -> bool:
    u = url.strip()
    return not u or "PLACEHOLDER" in u


def main(argv=None) -> int:
    ap = argparse.ArgumentParser(
        description="Download assets listed in assets/MANIFEST.csv into "
        "assets/raw/, verifying SHA-256 when the manifest "
        "records it. No URLs are hardcoded; only manifest "
        "source_url values are fetched."
    )
    ap.add_argument(
        "--manifest",
        default="assets/MANIFEST.csv",
        help="manifest CSV path (default: %(default)s)",
    )
    ap.add_argument(
        "--out-dir",
        default="assets/raw",
        help="download directory (default: %(default)s)",
    )
    ap.add_argument(
        "--timeout",
        type=float,
        default=30.0,
        help="per-download timeout in seconds (default: %(default)s)",
    )
    ap.add_argument(
        "--force",
        action="store_true",
        help="re-download over an existing file ONLY when no "
        "sha256 is recorded for it (never overrides a "
        "recorded-hash mismatch)",
    )
    ap.add_argument(
        "--dry-run",
        action="store_true",
        help="print what would happen without downloading",
    )
    args = ap.parse_args(argv)

    manifest = Path(args.manifest)
    if not manifest.is_file():
        print(f"error: manifest not found: {manifest}", file=sys.stderr)
        return 1

    with manifest.open(newline="", encoding="utf-8") as f:
        reader = csv.DictReader(f)
        fieldnames = reader.fieldnames or []
        missing = [c for c in REQUIRED_COLUMNS if c not in fieldnames]
        if missing:
            print(
                f"error: manifest {manifest} is missing required "
                f"column(s): {', '.join(missing)}",
                file=sys.stderr,
            )
            return 1
        has_sha256_col = "sha256" in fieldnames
        rows = list(reader)

    out_dir = Path(args.out_dir)
    results = []  # (id, file, status, detail)
    failures = 0

    for row in rows:
        asset_id = (row.get("id") or "").strip() or "<no id>"
        file_value = (row.get("file") or "").strip()
        source_url = (row.get("source_url") or "").strip()
        expected = (row.get("sha256") or "").strip().lower() if has_sha256_col else ""

        if not file_value:
            results.append((asset_id, file_value, "ERROR", "empty file column"))
            failures += 1
            continue
        # Never let a manifest row escape the output directory.
        dest_name = Path(file_value).name
        if dest_name != file_value:
            print(
                f"warning: {asset_id}: file '{file_value}' reduced to "
                f"basename '{dest_name}'",
                file=sys.stderr,
            )
        if is_placeholder(source_url):
            results.append(
                (asset_id, file_value, "SKIPPED", "empty/PLACEHOLDER source_url")
            )
            print(
                f"warning: {asset_id}: skipping placeholder source_url", file=sys.stderr
            )
            continue

        dest = out_dir / dest_name

        if dest.is_file() and not args.dry_run:
            existing = sha256_of(dest)
            if expected and existing == expected:
                results.append(
                    (asset_id, file_value, "PRESENT-OK", existing[:12] + "...")
                )
                continue
            if expected and existing != expected:
                results.append(
                    (
                        asset_id,
                        file_value,
                        "REFUSED-OVERWRITE",
                        f"existing {existing[:12]}... != manifest {expected[:12]}...",
                    )
                )
                failures += 1
                continue
            if not expected and not args.force:
                results.append(
                    (
                        asset_id,
                        file_value,
                        "PRESENT-UNVERIFIED",
                        "no sha256 recorded; keeping existing file",
                    )
                )
                print(
                    f"warning: {asset_id}: existing file kept, "
                    f"sha256 unverified (no hash in manifest)",
                    file=sys.stderr,
                )
                continue

        if args.dry_run:
            results.append((asset_id, file_value, "WOULD-DOWNLOAD", source_url))
            continue

        try:
            out_dir.mkdir(parents=True, exist_ok=True)
            req = urllib.request.Request(source_url, headers={"User-Agent": USER_AGENT})
            with urllib.request.urlopen(req, timeout=args.timeout) as resp:
                data = resp.read()
        except (urllib.error.URLError, TimeoutError, OSError) as e:
            results.append((asset_id, file_value, "ERROR", str(e)))
            failures += 1
            continue

        digest = sha256_of_bytes(data)
        if expected and digest != expected:
            results.append(
                (
                    asset_id,
                    file_value,
                    "HASH-MISMATCH",
                    f"got {digest[:12]}... expected {expected[:12]}...",
                )
            )
            failures += 1
            continue
        dest.write_bytes(data)
        if expected:
            status = "OK"
            detail = digest[:12] + "..."
        else:
            status = "OK-UNVERIFIED"
            detail = digest[:12] + "... (no sha256 in manifest; record it)"
            print(
                f"warning: {asset_id}: downloaded without a recorded "
                f"sha256; unverified",
                file=sys.stderr,
            )
        results.append((asset_id, file_value, status, detail))

    print(f"{'id':<24} {'file':<32} {'status':<18} detail")
    print("-" * 100)
    for asset_id, file_value, status, detail in results:
        print(f"{asset_id:<24} {file_value:<32} {status:<18} {detail}")
    print(f"{len(results)} row(s), {failures} failure(s)")
    return 1 if failures else 0


if __name__ == "__main__":
    raise SystemExit(main())
