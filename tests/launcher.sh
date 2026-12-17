#!/bin/sh
# bungee launcher test. Runs without a server: a copy of the real bin/bungee plus a fake curl.
# Usage: sh tests/launcher.sh   (works from any cwd)
SRC=$(cd "$(dirname "$0")/.." && pwd)
LAUNCHER_SRC="$SRC/bin/bungee"
PLUGIN_JSON_SRC="$SRC/.claude-plugin/plugin.json"
[ -f "$LAUNCHER_SRC" ] && [ -f "$PLUGIN_JSON_SRC" ] || { echo "launcher or plugin.json missing"; exit 2; }

# Isolate from the developer machine: no overrides, no real HOME cache, no real curl.
unset BUNGEE_BIN BUNGEE_HOME BUNGEE_NO_DOWNLOAD
ROOT=$(mktemp -d "${TMPDIR:-/tmp}/bungee-launcher-test.XXXXXX") || exit 2
trap 'rm -rf "$ROOT"' EXIT INT TERM HUP
export HOME="$ROOT/home"; mkdir -p "$HOME"

VER=$(sed -n 's/.*"version": *"\([^"]*\)".*/\1/p' "$PLUGIN_JSON_SRC" | head -n 1)
[ -n "$VER" ] || { echo "cannot read version"; exit 2; }

# Launcher copy lives in a path with spaces and has NO rust/ sibling, so a local dev build cannot satisfy the tests.
PLUG="$ROOT/plug in/bungee"
mkdir -p "$PLUG/bin" "$PLUG/.claude-plugin"
cp "$LAUNCHER_SRC" "$PLUG/bin/bungee"; chmod 755 "$PLUG/bin/bungee"
cp "$PLUGIN_JSON_SRC" "$PLUG/.claude-plugin/plugin.json"
L="$PLUG/bin/bungee"
[ ! -e "$PLUG/rust" ] || { echo "unexpected rust dir"; exit 2; }

FAKE="$ROOT/fakebin"; mkdir -p "$FAKE"
FIX="$ROOT/fix"; mkdir -p "$FIX"
LOG="$ROOT/curl.log"
cat > "$FAKE/curl" <<'EOF'
#!/bin/sh
# fake curl: logs args; serves fixtures by URL basename; never touches the network.
{ printf 'CALL'; for a in "$@"; do printf ' [%s]' "$a"; done; printf '\n'; } >> "$FAKE_LOG"
out=; url=
while [ $# -gt 0 ]; do
  case "$1" in -o) out=$2; shift ;; http*) url=$1 ;; esac
  shift
done
[ -n "$FAKE_SLEEP" ] && sleep "$FAKE_SLEEP"
base=${url##*/}
if [ -n "$FAKE_CURL_FAIL" ]; then printf 'partial' > "$out"; exit 22; fi
[ -f "$FAKE_FIX/$base" ] || exit 22
cp "$FAKE_FIX/$base" "$out"
EOF
cat > "$FAKE/uname" <<'EOF'
#!/bin/sh
case "$1" in -s) echo "${FAKE_OS:-Darwin}" ;; -m) echo "${FAKE_ARCH:-arm64}" ;; *) echo Darwin ;; esac
EOF
chmod 755 "$FAKE/curl" "$FAKE/uname"
export FAKE_LOG="$LOG" FAKE_FIX="$FIX"
export PATH="$FAKE:$PATH"

hash_of() { shasum -a 256 "$1" | awk '{print $1}'; }

make_fix() { # make_fix <target> [content-tag]
  _t=$1; _tag=${2:-good}
  rm -f "$FIX"/*
  printf '#!/bin/sh\necho "FAKE_BUNGEE_%s $*"\n[ "$1" = "--stdin" ] && cat\nexit 0\n' "$_tag" > "$FIX/bungee-$_t"
  printf '%s  bungee-%s\n%s  bungee-other\n' "$(hash_of "$FIX/bungee-$_t")" "$_t" "0000000000000000000000000000000000000000000000000000000000000000" > "$FIX/SHA256SUMS"
}

PASS=0; FAILN=0
ok()   { PASS=$((PASS+1)); echo "ok   - $1"; }
bad()  { FAILN=$((FAILN+1)); echo "FAIL - $1"; [ -n "$2" ] && echo "       $2"; }
check() { # check <name> <condition-exit-code> [detail]
  if [ "$2" -eq 0 ]; then ok "$1"; else bad "$1" "$3"; fi
}
calls() { if [ -f "$LOG" ]; then grep -c '^CALL' "$LOG"; else echo 0; fi; }
newcase() { # fresh BUNGEE_HOME and log
  CASE=$((CASE+1)); BH="$ROOT/home with space/$CASE"; rm -rf "$BH"; mkdir -p "$BH"; : > "$LOG"
  export BUNGEE_HOME="$BH"
}
CASE=0
OTHER_CWD="$ROOT/cwd elsewhere"; mkdir -p "$OTHER_CWD"
cd "$OTHER_CWD" || exit 2
A=aarch64-apple-darwin
X=x86_64-apple-darwin
B_A="/bin/bungee-$VER-$A"

# 1. fresh install downloads, verifies, runs; args with spaces kept
newcase; make_fix $A
OUT=$(sh "$L" run "a b" c 2>&1); RC=$?
check "fresh install runs binary (rc=0, args kept)" $([ $RC -eq 0 ] && [ "$OUT" = "FAKE_BUNGEE_good run a b c" ]; echo $?) "rc=$RC out=$OUT"
check "binary cached and executable" $([ -x "$BH$B_A" ]; echo $?)
check "exact release URLs (https, v$VER, no extension)" $(grep -q "\[https://github.com/fivetaku/bungee/releases/download/v$VER/bungee-$A\]" "$LOG" && grep -q "\[https://github.com/fivetaku/bungee/releases/download/v$VER/SHA256SUMS\]" "$LOG"; echo $?)
check "https-only flags, -q first" $(head -n 1 "$LOG" | grep -q '^CALL \[-q\] \[--proto\] \[=https\] \[--proto-redir\] \[=https\]'; echo $?)
check "no credential args or non-https URLs" $(! grep -Eq '\[(-u|--user|-n|--netrc|-H|--header|-b|--cookie|-E|--cert|http://[^]]*)\]' "$LOG"; echo $?)
check "no temp leftovers" $([ -z "$(find "$BH" -name '.dl.*' -o -name '*.part' | head -n 1)" ]; echo $?)

# 2. cache hit: no network, works even if curl would fail
: > "$LOG"
OUT=$(FAKE_CURL_FAIL=1 sh "$L" again 2>&1); RC=$?
check "cache hit offline, no curl call" $([ $RC -eq 0 ] && [ "$OUT" = "FAKE_BUNGEE_good again" ] && [ "$(calls)" -eq 0 ]; echo $?) "rc=$RC calls=$(calls)"

# 3. stdin preserved (fresh download path and cache path)
newcase; make_fix $A
OUT=$(printf 'hello-stdin' | sh "$L" --stdin 2>&1)
check "stdin preserved on download path" $([ "$OUT" = "FAKE_BUNGEE_good --stdin
hello-stdin" ]; echo $?) "out=$OUT"
OUT=$(printf 'second-stdin' | sh "$L" --stdin 2>&1)
check "stdin preserved on cache path" $([ "$OUT" = "FAKE_BUNGEE_good --stdin
second-stdin" ]; echo $?) "out=$OUT"

# 4. tampered binary -> rejected, not run, not cached
newcase; make_fix $A
printf '#!/bin/sh\necho EVIL\n' > "$FIX/bungee-$A"
OUT=$(sh "$L" x 2>&1); RC=$?
check "tampered binary rejected" $([ $RC -eq 3 ] && echo "$OUT" | grep -q '"error":"checksum_mismatch"' && ! echo "$OUT" | grep -q EVIL; echo $?) "rc=$RC out=$OUT"
check "tampered binary not cached, no leftovers" $([ -z "$(find "$BH" -type f | head -n 1)" ]; echo $?)

# 5. SHA256SUMS lacks entry / malformed / duplicate / uppercase accepted
newcase; make_fix $A; printf '%s  bungee-other\n' "$(hash_of "$FIX/bungee-$A")" > "$FIX/SHA256SUMS"
OUT=$(sh "$L" 2>&1); RC=$?
check "missing SHA256SUMS entry rejected" $([ $RC -eq 3 ] && echo "$OUT" | grep -q checksum_missing; echo $?) "rc=$RC out=$OUT"
newcase; make_fix $A; printf 'abc123  bungee-%s\n' "$A" > "$FIX/SHA256SUMS"
OUT=$(sh "$L" 2>&1); RC=$?
check "short hash rejected" $([ $RC -eq 3 ] && echo "$OUT" | grep -q checksum_invalid; echo $?) "rc=$RC out=$OUT"
newcase; make_fix $A; H=$(hash_of "$FIX/bungee-$A"); printf '%s  bungee-%s\n%s  bungee-%s\n' "$H" "$A" "$H" "$A" > "$FIX/SHA256SUMS"
OUT=$(sh "$L" 2>&1); RC=$?
check "duplicate entries rejected" $([ $RC -eq 3 ] && echo "$OUT" | grep -q checksum_missing; echo $?) "rc=$RC out=$OUT"
newcase; make_fix $A; H=$(hash_of "$FIX/bungee-$A" | tr a-f A-F); printf '%s *bungee-%s\r\n' "$H" "$A" > "$FIX/SHA256SUMS"
OUT=$(sh "$L" ok 2>&1); RC=$?
check "binary-mode '*name' + CRLF + uppercase hex accepted" $([ $RC -eq 0 ] && [ "$OUT" = "FAKE_BUNGEE_good ok" ]; echo $?) "rc=$RC out=$OUT"
newcase; make_fix $A; H=$(hash_of "$FIX/bungee-$A"); printf '%s  bungee-%sX\n' "$H" "$A" > "$FIX/SHA256SUMS"
OUT=$(sh "$L" 2>&1); RC=$?
check "hash for a different file name rejected" $([ $RC -eq 3 ]; echo $?) "rc=$RC"

# 6. download error with partial file
newcase; make_fix $A
OUT=$(FAKE_CURL_FAIL=1 sh "$L" 2>&1); RC=$?
check "download error -> download_failed, nothing cached" $([ $RC -eq 3 ] && echo "$OUT" | grep -q download_failed && [ -z "$(find "$BH" -type f | head -n 1)" ]; echo $?) "rc=$RC out=$OUT"
newcase; rm -f "$FIX"/*
OUT=$(sh "$L" 2>&1); RC=$?
check "release asset missing (curl -f exit 22) -> download_failed" $([ $RC -eq 3 ] && echo "$OUT" | grep -q download_failed; echo $?) "rc=$RC out=$OUT"

# 7. BUNGEE_NO_DOWNLOAD: no network at all
newcase; make_fix $A
OUT=$(BUNGEE_NO_DOWNLOAD=1 sh "$L" 2>&1); RC=$?
check "BUNGEE_NO_DOWNLOAD=1 makes no curl call" $([ $RC -eq 3 ] && echo "$OUT" | grep -q binary_not_built && [ "$(calls)" -eq 0 ]; echo $?) "rc=$RC calls=$(calls) out=$OUT"
mkdir -p "$BH/bin"; printf '#!/bin/sh\necho LEGACY "$@"\n' > "$BH$B_A"; chmod 755 "$BH$B_A"
OUT=$(BUNGEE_NO_DOWNLOAD=1 sh "$L" q 2>&1); RC=$?
check "pre-existing cache (no sidecar) still used with NO_DOWNLOAD" $([ $RC -eq 0 ] && [ "$OUT" = "LEGACY q" ] && [ "$(calls)" -eq 0 ]; echo $?) "rc=$RC out=$OUT"

# 8. cached binary tampered after install (sidecar present)
newcase; make_fix $A; sh "$L" >/dev/null 2>&1
printf '#!/bin/sh\necho EVIL\n' > "$BH$B_A"; chmod 755 "$BH$B_A"
OUT=$(BUNGEE_NO_DOWNLOAD=1 sh "$L" 2>&1); RC=$?
check "tampered cache not executed offline" $([ $RC -eq 3 ] && ! echo "$OUT" | grep -q EVIL; echo $?) "rc=$RC out=$OUT"
printf '#!/bin/sh\necho EVIL\n' > "$BH$B_A"; chmod 755 "$BH$B_A"; make_fix $A
printf '%s  bungee-%s\n' "$(hash_of "$FIX/bungee-$A")" "$A" > "$BH$B_A.sha256"
OUT=$(sh "$L" heal 2>&1); RC=$?
check "tampered cache is replaced by a verified download" $([ $RC -eq 0 ] && [ "$OUT" = "FAKE_BUNGEE_good heal" ]; echo $?) "rc=$RC out=$OUT"

# 9. BUNGEE_BIN override and local rust build compatibility
newcase; make_fix $A
printf '#!/bin/sh\necho OVERRIDE "$@"\n' > "$ROOT/ovr"; chmod 755 "$ROOT/ovr"
OUT=$(BUNGEE_BIN="$ROOT/ovr" sh "$L" z 2>&1)
check "BUNGEE_BIN override, no curl" $([ "$OUT" = "OVERRIDE z" ] && [ "$(calls)" -eq 0 ]; echo $?) "out=$OUT"
OUT=$(BUNGEE_BIN="$ROOT/nonexistent" sh "$L" z 2>&1)
check "non-executable BUNGEE_BIN falls through to cache/download" $([ "$OUT" = "FAKE_BUNGEE_good z" ]; echo $?) "out=$OUT"
mkdir -p "$PLUG/rust/target/release"; printf '#!/bin/sh\necho LOCALBUILD "$@"\n' > "$PLUG/rust/target/release/bungee"; chmod 755 "$PLUG/rust/target/release/bungee"
newcase; make_fix $A
OUT=$(sh "$L" w 2>&1)
check "local rust/target/release/bungee preferred (explicit fixture only)" $([ "$OUT" = "LOCALBUILD w" ] && [ "$(calls)" -eq 0 ]; echo $?) "out=$OUT"
rm -rf "$PLUG/rust"

# 10. architectures and unsupported OS
newcase; make_fix $X
OUT=$(FAKE_ARCH=x86_64 sh "$L" i 2>&1)
check "x86_64 uses bungee-x86_64-apple-darwin" $([ "$OUT" = "FAKE_BUNGEE_good i" ] && grep -q "download/v$VER/bungee-$X\]" "$LOG" && [ -x "$BH/bin/bungee-$VER-$X" ]; echo $?) "out=$OUT"
newcase; make_fix $A
OUT=$(FAKE_OS=Linux FAKE_ARCH=x86_64 sh "$L" 2>&1); RC=$?
check "unsupported OS -> rc 3, no curl" $([ $RC -eq 3 ] && echo "$OUT" | grep -q unsupported_os && [ "$(calls)" -eq 0 ]; echo $?) "rc=$RC out=$OUT"

# 11. concurrent first runs
newcase; make_fix $A
for i in 1 2 3 4 5 6; do
  ( FAKE_SLEEP=0.3 sh "$L" "c$i" > "$ROOT/conc.$i" 2>&1; echo $? > "$ROOT/conc.$i.rc" ) &
done
wait
CONC_OK=0
for i in 1 2 3 4 5 6; do
  [ "$(cat "$ROOT/conc.$i.rc")" = 0 ] && [ "$(cat "$ROOT/conc.$i")" = "FAKE_BUNGEE_good c$i" ] || CONC_OK=1
done
check "6 concurrent first runs all succeed" $CONC_OK
check "concurrent runs leave one binary, one sidecar, no temp" $([ "$(find "$BH" -type f | wc -l | tr -d ' ')" -eq 2 ] && [ -z "$(find "$BH" -name '.dl.*' | head -n 1)" ]; echo $?)

# 12. launcher location independent of cwd (relative invocation)
newcase; make_fix $A
OUT=$(cd "$PLUG" && sh bin/bungee rel 2>&1)
check "works from another cwd via relative path" $([ "$OUT" = "FAKE_BUNGEE_good rel" ]; echo $?) "out=$OUT"

echo "---- $PASS passed, $FAILN failed"
[ "$FAILN" -eq 0 ]
