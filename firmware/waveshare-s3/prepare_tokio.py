"""Prepare the pinned Tokio source for the ESP32-S3 build. Accepts a cached .crate path."""
import hashlib
import os
from pathlib import Path
import subprocess
import sys
import tarfile
import tempfile
import urllib.request

ROOT = Path(__file__).resolve().parent
PACKAGE = "tokio-1.51.6"
SHA256 = "a13e32eacd0222f9658be2ccbd83b718bfd9bfb0d54b5921913c184cb86124a5"


def prepare(archive=None):
    parent = ROOT / "target/vendor"
    parent.mkdir(parents=True, exist_ok=True)
    patch = ROOT / "tokio-xtensa.patch"
    marker = hashlib.sha256(patch.read_bytes()).hexdigest() + ":" + SHA256
    dest = parent / PACKAGE
    if dest.exists():
        if (dest / ".prepared").read_text() == marker:
            return
        raise SystemExit(f"Remove the outdated generated directory {dest} and retry")
    with tempfile.TemporaryDirectory(dir=parent) as tmp:
        if archive is None:
            archive = Path(tmp) / (PACKAGE + ".crate")
            urllib.request.urlretrieve(f"https://static.crates.io/crates/tokio/{PACKAGE}.crate", archive)
        if hashlib.sha256(archive.read_bytes()).hexdigest() != SHA256:
            raise ValueError("Tokio archive checksum mismatch")
        with tarfile.open(archive) as src:
            src.extractall(tmp, filter="data")
        source = Path(tmp) / PACKAGE
        subprocess.run(["git", "apply", str(patch)], cwd=source,
                       check=True, env={**os.environ, "GIT_CEILING_DIRECTORIES": tmp})
        (source / ".prepared").write_text(marker)
        source.rename(dest)


if __name__ == "__main__":
    prepare(Path(sys.argv[1]) if len(sys.argv) > 1 else None)
