#!/usr/bin/env bash
# Exercises the checksum logic from .github/workflows/release.yml "Package (unix)"
# under both tool availability scenarios (Linux sha256sum, macOS-only shasum).
set -eu

REPO_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
TEST_DIR=$(mktemp -d /tmp/pkgtest.XXXXXX)
trap 'rm -rf "$TEST_DIR"' EXIT

mkdir -p "$TEST_DIR/stage" "$TEST_DIR/dist" "$TEST_DIR/fakebin"
cp "$REPO_DIR/target/release/rstdl" "$TEST_DIR/stage/rstdl"
cp -r "$REPO_DIR/extension" "$TEST_DIR/stage/extension"
cp "$REPO_DIR/README.md" "$REPO_DIR/LICENSE" "$TEST_DIR/stage/"

cd "$TEST_DIR"
tar -C stage -czf dist/rstdl-universal-apple-darwin.tar.gz .

# Minimal shasum replacement that emits the same "<hash>  <name>" format.
cat > shasum <<'PY'
#!/usr/bin/env python3
import sys, hashlib, os
i = sys.argv.index("-a")
algo = {"256": "sha256"}.get(sys.argv[i + 1], sys.argv[i + 1])
if "-c" in sys.argv:
    fname = sys.argv[-1]
    with open(fname) as f:
        for line in f:
            want, name = line.rstrip("\n").split("  ")
            got = hashlib.sha256(open(name, "rb").read()).hexdigest()
            print(f"{name}: {'OK' if got == want else 'FAILED'}")
            if got != want:
                sys.exit(1)
    sys.exit(0)
name = sys.argv[-1]
h = hashlib.new(algo)
with open(name, "rb") as f:
    h.update(f.read())
print(f"{h.hexdigest()}  {name}")
PY
chmod +x shasum

# --- Branch 1: sha256sum present (Linux) ---
echo "=== branch 1: sha256sum available ==="
if command -v sha256sum >/dev/null 2>&1; then
    SHA=sha256sum
else
    SHA="shasum -a 256"
fi
echo "selected: $SHA"
(cd dist && $SHA rstdl-universal-apple-darwin.tar.gz > rstdl-universal-apple-darwin.tar.gz.sha256)
cat dist/rstdl-universal-apple-darwin.tar.gz.sha256
(cd dist && sha256sum -c rstdl-universal-apple-darwin.tar.gz.sha256)
echo "branch 1 OK"

# --- Branch 2: shasum only (macOS) ---
echo "=== branch 2: shasum only ==="
# Build a PATH that hides sha256sum but exposes our shasum.
for t in sh cd pwd cat python3; do
    ln -sf "$(command -v $t)" "$TEST_DIR/fakebin/$t"
done
cat > "$TEST_DIR/fakebin/shasum" <<'PY'
#!/usr/bin/env python3
import sys, hashlib, os
i = sys.argv.index("-a")
algo = {"256": "sha256"}.get(sys.argv[i + 1], sys.argv[i + 1])
if "-c" in sys.argv:
    fname = sys.argv[-1]
    with open(fname) as f:
        for line in f:
            want, name = line.rstrip("\n").split("  ")
            got = hashlib.sha256(open(name, "rb").read()).hexdigest()
            print(f"{name}: {'OK' if got == want else 'FAILED'}")
            if got != want:
                sys.exit(1)
    sys.exit(0)
name = sys.argv[-1]
h = hashlib.new(algo)
with open(name, "rb") as f:
    h.update(f.read())
print(f"{h.hexdigest()}  {name}")
PY
chmod +x "$TEST_DIR/fakebin/shasum"
env PATH="$TEST_DIR/fakebin" /bin/bash -c '
    if command -v sha256sum >/dev/null 2>&1; then SHA=sha256sum; else SHA="shasum -a 256"; fi
    echo "selected: $SHA"
    cd "$1/dist"
    $SHA rstdl-universal-apple-darwin.tar.gz > fallback.sha256
' _ "$TEST_DIR"
cat "$TEST_DIR/dist/fallback.sha256"
(cd "$TEST_DIR/dist" && sha256sum -c fallback.sha256) # linux installer path
(cd "$TEST_DIR/dist" && "$TEST_DIR/shasum" -a 256 -c fallback.sha256) # macOS installer path
echo "branch 2 OK"
echo ALL-OK
