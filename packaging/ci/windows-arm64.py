"""Use nanocodec's Rust NEON kernels where the AV1 assembly requires ELF.

Run after cargo fetch. The override is local to the build directory. Never
modify Cargo's shared registry, the lockfile or the GPU H.264/H.265 paths.
Remove when the upstream crate ships COFF support.
"""
import hashlib
import json
import os
from pathlib import Path
import tarfile
import tomllib

name = "nanocodec-dsp"
version = "0.18.0"
checksum = "78a1884987bd29c1e3e2b13cd670731f9b902dbe2561118c2b190f272d64bbda"
packages = tomllib.loads(Path("Cargo.lock").read_text())["package"]
package, = (entry for entry in packages if entry["name"] == name)
if (package["version"], package["checksum"]) != (version, checksum):
    raise RuntimeError("Recheck Windows ARM64 assembly support before updating nanocodec-dsp")

home = Path(os.environ.get("CARGO_HOME", Path.home() / ".cargo"))
cache = home / "registry/cache"
archive, = cache.glob(f"index.crates.io-*/{name}-{version}.crate")
target = Path("target/ci/windows-arm64").resolve()
target.mkdir(parents=True, exist_ok=True)
with archive.open("rb") as stream:
    if hashlib.file_digest(stream, "sha256").hexdigest() != checksum:
        raise ValueError("Unexpected nanocodec-dsp archive")
    stream.seek(0)
    with tarfile.open(fileobj=stream, mode="r:gz") as crate:
        crate.extractall(target, filter="data")

root = target / f"{name}-{version}"
folder = root / "src/txfm/av1_inverse"


def replace_once(filename, before, after):
    path = folder / filename
    source = path.read_text(encoding="utf-8")
    if source.count(before) != 1:
        raise ValueError(f"Unexpected upstream code in {filename}")
    path.write_text(source.replace(before, after), encoding="utf-8")


replace_once("mod.rs", "pub(crate) mod dav1d_neon;",
             '#[cfg(not(windows))]\npub(crate) mod dav1d_neon;')
replace_once("kernels.rs", "            direct_i16: super::dav1d_neon::table(),",
             '            #[cfg(not(windows))]\n            direct_i16: super::dav1d_neon::table(),')
(target / "cargo.toml").write_text(f"paths = [{json.dumps(root.as_posix())}]\n")
