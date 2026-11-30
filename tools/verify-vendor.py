"""Verify the checksum-pinned BRC-20 source without network access."""
import hashlib,json,pathlib
root=pathlib.Path(__file__).resolve().parents[1]/"vendor/brc20-prog"
manifest=json.loads((root/"provenance.json").read_text(encoding="utf-8"))
expected=manifest["files_sha256"]
actual={p.relative_to(root).as_posix():hashlib.sha256(p.read_bytes()).hexdigest() for p in root.rglob("*") if p.is_file() and p.name!="provenance.json"}
assert actual==expected,"vendored BRC-20 source differs from the reviewed manifest"
print("Verified BRC-20",manifest["version"],"source:",len(actual),"files")
