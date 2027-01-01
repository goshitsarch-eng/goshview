"""Serve this bundle's immutable image only to the local Cpak client."""
import hashlib
import http.server
import json
from pathlib import Path
import shutil
import subprocess
import sys
import threading

ROOT = Path(__file__).resolve().parent
IMAGE = ROOT / "image"
PACKAGE = ROOT / "cpak.json"
REPO = "local/goshview"
ORIGIN = "github.com/goshitsarch-eng/goshview"


def blob(desc):
    algorithm, digest = desc["digest"].split(":")
    if algorithm != "sha256" or len(digest) != 64 or not all(c in "0123456789abcdef" for c in digest):
        raise ValueError("Expected a SHA-256 descriptor")
    path = IMAGE / "blobs" / algorithm / digest
    if path.stat().st_size != desc["size"] or path.is_symlink():
        raise ValueError("Invalid OCI blob")
    with path.open("rb") as stream:
        if hashlib.file_digest(stream, algorithm).hexdigest() != digest:
            raise ValueError("Cpak image checksum mismatch")
    return path


def inspect():
    manifest, = json.loads((IMAGE / "index.json").read_text())["manifests"]
    path = blob(manifest)
    data = json.loads(path.read_text())
    urls = {f"/v2/{REPO}/manifests/{manifest['digest']}": (manifest, path)}
    for desc in [data["config"], *data["layers"]]:
        urls[f"/v2/{REPO}/blobs/{desc['digest']}"] = (desc, blob(desc))
    config = json.loads(blob(data["config"]).read_text())
    return manifest["digest"], config["architecture"], urls


def prepare(arch, version):
    digest, actual, _ = inspect()
    if actual != arch:
        raise ValueError(f"Expected {arch}, got {actual}")
    manifest = {
        "manifest_version": "3.0",
        "name": "Goshview",
        "description": "Remote desktop viewer and Linux host",
        "version": version,
        "image": f"127.0.0.1:51847/{REPO}@{digest}",
        "binaries": ["/usr/bin/goshview", "/usr/bin/goshview-host"],
        "desktop_entries": ["/usr/share/applications/goshview.desktop"],
        "form_factors": ["desktop"],
        "override": {"socketWayland": True, "displayX11": False, "deviceDri": True,
                     "socketPulseAudio": True, "network": True},
    }
    PACKAGE.write_text(json.dumps(manifest, indent=2) + "\n")


class Registry(http.server.BaseHTTPRequestHandler):
    def do_HEAD(self):
        self.send_blob(False)

    def do_GET(self):
        self.send_blob(True)

    def send_blob(self, body):
        if self.path == "/v2/":
            self.send_response(200)
            self.end_headers()
            return
        if self.path not in self.server.urls:
            self.send_error(404)
            return
        desc, path = self.server.urls[self.path]
        self.send_response(200)
        self.send_header("Content-Type", desc["mediaType"])
        self.send_header("Content-Length", str(desc["size"]))
        self.send_header("Docker-Content-Digest", desc["digest"])
        self.end_headers()
        if body:
            with path.open("rb") as stream:
                shutil.copyfileobj(stream, self.wfile)


def run(command, args):
    digest, arch, urls = inspect()
    if json.loads(PACKAGE.read_text())["image"] != f"127.0.0.1:51847/{REPO}@{digest}":
        raise ValueError("Manifest points outside this bundle")
    print("Verified", arch, digest, flush=True)
    if command == "verify":
        return
    if command not in ("dev", "test"):
        raise SystemExit("Use verify, test or dev")
    with http.server.ThreadingHTTPServer(("127.0.0.1", 51847), Registry) as server:
        server.urls = urls
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            subprocess.run(["cpak", command, str(PACKAGE), "--origin", ORIGIN, *args], check=True)
        finally:
            server.shutdown()


if __name__ == "__main__":
    if sys.argv[1:2] == ["prepare"]:
        prepare(*sys.argv[2:])
    else:
        run(sys.argv[1] if len(sys.argv) > 1 else "test", sys.argv[2:])
