#!/usr/bin/env bash
# Local code-quality analysis. Usage: scripts/quality/run.sh <fast|slow|dupes|complexity|arch|static|dynamic>
# Reports land in target/quality/. Missing optional tools are skipped with a notice.
set -uo pipefail
cd "$(dirname "$0")/../.."
out=target/quality; mkdir -p "$out"
have() { command -v "$1" >/dev/null 2>&1; }
status=0

dupes() {
  bunx --bun jscpd@5 --min-lines 15 --min-tokens 120 --reporters console,json --output "$out/jscpd" \
    --ignore '**/node_modules/**,**/target/**,**/vendor/**,**/generated/**,**/*.lock,**/dist/**,**/.astro/**' \
    --format rust,typescript,tsx,javascript,vue server/crates server/extensions chat/src apps website operator colony 2>&1 | tail -25 | tee "$out/dupes.txt"
}
complexity() { python3 scripts/quality/complexity.py 25 | tee "$out/complexity.md"; }
arch() {
  python3 scripts/quality/arch.py | tee "$out/arch-rust.md"
  (cd chat && bunx --bun dependency-cruiser@18 --no-config --output-type err-long src 2>&1 | tail -20 | tee "../$out/arch-chat.txt") || status=1
  if have cargo-modules; then (cd server && cargo modules orphans --package waddle-xmpp 2>&1 | tee "../$out/orphans.txt"); fi
}
static() {
  (cd server && cargo clippy --workspace --all-targets -- -W clippy::cognitive_complexity -W clippy::too_many_lines \
    -W clippy::too_many_arguments -W clippy::type_complexity -W clippy::large_enum_variant 2>&1 | tee "../$out/clippy-quality.txt" | tail -5)
  have cargo-deny && (cd server && cargo deny check 2>&1 | tail -15) || echo "skip: cargo-deny not installed"
  have cargo-machete && (cd server && cargo machete 2>&1 | tail -15) || echo "skip: cargo-machete not installed"
  (cd chat && bunx --bun knip 2>&1 | tail -20) || status=1
}
dynamic() {
  have cargo-llvm-cov && (cd server && cargo llvm-cov nextest --workspace --summary-only 2>&1 | tail -30) || echo "skip: cargo-llvm-cov not installed"
  echo "Miri/sanitizers/fuzz: run via 'cargo +nightly miri test -p waddle-xmpp-core' (slow tier, not in PR checks)."
}
case "${1:-fast}" in
  dupes) dupes ;; complexity) complexity ;; arch) arch ;; static) static ;; dynamic) dynamic ;;
  fast) complexity; dupes; arch ;;
  slow) static; dynamic ;;
  *) echo "unknown tier" >&2; exit 2 ;;
esac
exit $status
