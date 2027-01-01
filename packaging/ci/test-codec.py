"""Stage the Cisco OpenH264 reference DLL for Windows x64 tests only."""
import bz2
import hashlib
import os
from pathlib import Path
import subprocess

url = "https://ciscobinary.openh264.org/openh264-2.7.0-win64.dll.bz2"
data = subprocess.check_output(["curl.exe", "--disable", "--fail", "--max-time", "90", url])
if hashlib.sha256(data).hexdigest() != "7073fda55e904ac515f787d9728c4bcf9965ec7c91c9f84eae3f260ef9b9b37c":
    raise ValueError("Unexpected OpenH264 archive")
dll = bz2.decompress(data)
if hashlib.sha256(dll).hexdigest() != "0ef5e7f3b38753b15c13afa0418d4d7805fa228e6adfd3e425bbf758cff1c288":
    raise ValueError("Unexpected OpenH264 DLL")
folder = Path(os.environ["RUNNER_TEMP"]) / "test-codec"
folder.mkdir()
(folder / "openh264.dll").write_bytes(dll)
with open(os.environ["GITHUB_PATH"], "a", encoding="utf-8") as f:
    print(folder, file=f)
