#!/bin/sh
# Decodes the H.265 standard's conformance streams on this computer's GPU and
# compares every picture with the standard's. For trying a GPU or driver that
# goshview has not met. The streams, some 100 MB, are fetched from the ITU into
# target/hevc-conformance once.
#
#   tools/hevc-conformance.sh           every 8-bit stream
#   tools/hevc-conformance.sh TILES     the ones with TILES in their names
set -eu
cd "$(dirname "$0")/.."

from=https://www.itu.int/wftp3/av-arch/jctvc-site/bitstream_exchange/draft_conformance/HEVC_v1
to=$PWD/target/hevc-conformance
mkdir -p "$to/zips" "$to/streams"

if [ ! -e "$to/fetched" ]; then
    curl -fsS "$from/" |
        grep -o '[A-Za-z0-9_]*\.zip"' | tr -d '"' | sort -u |
        grep -vi main10 >"$to/names"
    while read -r name; do
        [ -s "$to/zips/$name" ] || curl -fsS -o "$to/zips/$name" "$from/$name"
    done <"$to/names"
    # Only the stream and its checksum are taken out of each archive, to names
    # chosen here.
    python3 -I - "$to" <<'PYTHON'
import os, re, sys, zipfile

to = sys.argv[1]
for archive in sorted(os.listdir(f"{to}/zips")):
    stream = checksum = None
    with zipfile.ZipFile(f"{to}/zips/{archive}") as packed:
        for member in packed.infolist():
            name = member.filename.lower()
            if member.is_dir() or name.startswith("__macosx"):
                continue
            if name.endswith((".bit", ".bin")):
                stream = member
            elif name.endswith(".md5") and (checksum is None or "yuv" in name):
                checksum = member
        if stream is None or checksum is None:
            print(f"{archive}: no stream or no checksum", file=sys.stderr)
            continue
        found = re.search(rb"[0-9a-fA-F]{32}", packed.read(checksum))
        folder = f"{to}/streams/" + re.sub(r"[^A-Za-z0-9_]", "_", archive[:-4])
        os.makedirs(folder, exist_ok=True)
        with open(f"{folder}/stream.bit", "wb") as out:
            out.write(packed.read(stream))
        with open(f"{folder}/md5", "w") as out:
            out.write(found.group(0).decode().lower() if found else "")
PYTHON
    : >"$to/fetched"
fi

GOSHVIEW_HEVC_STREAMS=$to/streams GOSHVIEW_HEVC_ONLY=${1:-} \
    cargo test -q -p goshview-codec --lib streams_decode_to_their_checksums -- \
    --ignored --nocapture
