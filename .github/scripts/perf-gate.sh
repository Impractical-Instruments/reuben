#!/usr/bin/env bash
# Perf regression gate.
#
# Compares instruction counts (callgrind `Ir`) between the PR's library code and a baseline
# ref, using the PR's *own* bench harness for both sides — so a bench that doesn't exist yet
# on the baseline commit still works (we never swap the benches). Deterministic instruction
# counts mean no wall-clock flake on the shared runner.
#
# THREE LAYERS, each gated independently so one can't mask the other:
#   - macro_iai: end-to-end `render_block` per instrument.
#   - micro_iai: per-operator `process` (needs the `bench` feature's crate-private bridge).
#   - construct_iai: parse + build + instantiate, swept across node counts. The other two gate
#     cost paid per block; this one gates cost paid once per Swap on the caller's thread.
# All layers' baselines are saved on one swap to the baseline ref, then all are compared on one swap
# back (each swap is a rebuild). If a layer's harness postdates the baseline
# (e.g. the PR that introduces micro_iai — the baseline `src/` has no `bench_support`), that
# layer's baseline build fails and its comparison is skipped with a note, while the other still gates.
# A skipped layer still runs once at HEAD: the history point and the construct growth factor need no
# baseline, so a missing one must not cost them.
#
# Within the micro layer we also skip PER OPERATOR: an operator the PR added or renamed isn't in the
# baseline registry, so benching it against the baseline `src/` would panic and abort the whole layer.
# We compute those baseline-absent kinds (HEAD's micro census minus the baseline's) and pass them in
# REUBEN_MICRO_BENCH_SKIP to BOTH runs, so each new operator is dropped from the comparison
# symmetrically while every operator that existed at the base is still benched and gated.
#
# What we DO swap to the baseline ref: the engine source of EVERY crate in reuben-core's build
# closure (reuben-core + reuben-macros + reuben-contract + reuben-pattern +
# reuben-midi-file `src/`), the instrument fixtures (`instruments/`), AND the build config
# (`.cargo/config.toml`), together. Swapping reuben-core/src alone is not enough: its operators call
# `Self::contract()`, emitted by the reuben-macros proc-macro — so a PR that changes that macro
# (as a past macro-changing PR did) leaves baseline reuben-core/src compiled against HEAD's macro, which no longer
# emits `contract`, and the baseline build fails. Moving the whole source closure together keeps
# the snapshot self-consistent. Bench harnesses (`benches/`) are never swapped; `bench_support`
# lives in reuben-core/src, so a baseline that predates it still skips the micro layer as intended.
# The harness embeds those JSONs via `include_str!`, and the JSON is a *wire
# format versioned with the engine* — a format-migration PR (e.g. one that moved op params
# to `Float`/`Enum` inputs) makes the new JSON unloadable by old `src/`. Swapping only
# `src/` would then bench old code against new-format JSON, which mis-loads into a cheap
# degenerate graph and produces a bogus, far-too-low baseline (a false regression of
# several hundred %). Each side must read JSON valid for ITS OWN engine, so we hold the
# *semantic* workload fixed (same instrument, same notes) while letting code AND its data
# representation move together. For non-format PRs the fixtures are byte-identical across
# refs, so this is a no-op and the comparison is unchanged. A fixture only HEAD has stays in place for
# the baseline build, and that build leaves one its engine cannot load out of the codegen instead of
# failing on it (see checkout_swap_set).
#
# `.cargo/config.toml` moves with `src/` too, so a build-config perf change (e.g. raising
# `target-cpu`, tuning a `[profile]` rustflag) is A/B'd rather than applied to BOTH sides and thus
# made invisible — codegen config is a first-order perf lever, and an unmeasured one means a config
# regression sails through green. Cost is self-limiting: rustflags fingerprint into the whole build
# graph, so when the config DIFFERS each side is a full-graph rebuild (deps included) — but when the
# PR leaves config untouched the bytes are identical across refs, the fingerprint is unchanged, and
# nothing extra rebuilds (a no-op like the fixtures). We swap config but NOT the toolchain
# (`rust-toolchain.toml`) or lockfile (`Cargo.lock`): those move the compiler/dep APIs and would skew
# the "HEAD bench harness compiles against baseline src" invariant the layer-skip logic relies on —
# the same reason `benches/` are never swapped.
#
#   FAIL (exit 1): any benched instrument regresses Ir by > 10%  (enforced by callgrind
#                  itself via --callgrind-limits; the authoritative verdict).
#   WARN:          3%..10% — surfaced in the job summary + as a GH annotation, non-blocking.
#
# PLUS one gate the baseline comparison structurally cannot make — see `scaling_gate` at the
# bottom: a build whose cost per node grows with node count reads as a perfectly ordinary number
# at any single size, and a PR that makes it worse moves every construct case by the same few
# percent. Only the ratio BETWEEN two sizes tells linear from superlinear, so the construct layer
# is additionally gated on its own absolute growth factor, with no reference to the baseline.
#
# Run by hand, it wants a clean swap set: the swaps rewrite those paths from git, so it refuses to
# start (exit 2) while any of them carries staged, unstaged or untracked changes, a file flagged
# assume-unchanged or skip-worktree, or an ignored file at a path the baseline tracks.
#
# Arg 1: baseline commit SHA (empty => no comparison, just run once).
set -uo pipefail
# The baseline loop exports this for its own builds; one inherited from the caller would reach every
# HEAD build too, including the paths that never run a baseline (see checkout_swap_set).
unset REUBEN_CODEGEN_SKIP_UNLOADABLE

BASE_SHA="${1:-}"
# The crate the bench *targets* live in. Not the crate they measure: every realistic workload is an
# instrument document, so the harnesses sit with the loader, while what they time is the render path
# below. `ENGINE_PKG` is that render crate — it owns the operator set, and so the census this script
# reads to build the new-operator skip list.
PKG="reuben-document"
ENGINE_PKG="reuben-core"
# The iai layers. Only micro_iai needs a feature — `bench`, for the crate-private `Io` bridge. That
# feature only compiles `bench_support` (dead code for the other two), so it leaves their Ir
# byte-stable — safe to pass on every run.
BENCHES=("macro_iai" "micro_iai" "construct_iai")
# reuben-document's OWN `bench` feature, NOT the `reuben-core/bench` it forwards to. Naming the
# forwarded feature looks equivalent and is not: the micro `[[bench]]` targets declare
# `required-features = ["bench"]`, and cargo matches that against THIS package's feature names — so
# `--features reuben-core/bench` enables the bridge and still leaves those targets unbuilt. Cargo
# reports it as an error, which the layer-skip probe below classified as a harness gap, so the micro
# layer reported green having never run. Same string as `cargo reuben-bench` in
# `.cargo/config.toml`; keep the two in step.
FEATURES="bench"
# The benched crate's full source closure — every crate whose `src/` feeds the build (see header).
# These move to the baseline ref together so the snapshot is self-consistent; the bench crate's
# `src/` alone would leave operator `Self::contract()` calls compiled against HEAD's macro.
# reuben-core is named explicitly: the benches sit in reuben-document, but what they measure is
# reuben-core's render and instantiate paths, so a perf change there must A/B with them.
# reuben-api is here for the construct layer's codegen cases: reuben-codegen-check, a bench
# dev-dependency, runs the codegen from its build script through reuben-api's build-script entry
# point, so HEAD's window compiled against a baseline reuben-document would not be a snapshot of
# anything. reuben-codegen-check itself is harness, like `benches/`, and is not swapped: its `src/`
# only includes what its `build.rs` writes, so swapping one without the other breaks the pair.
# reuben-native is excluded: it is not in `cargo bench -p reuben-document`'s build graph. If a new
# crate joins the closure and is missed here, the baseline library build fails and the hard-fail
# guard below trips (rather than masking it as a skip). Add it to ci.yml's `bench` path filter too,
# or a PR that touches only that crate never runs this gate.
SRC=(
  "crates/${PKG}/src"
  "crates/${ENGINE_PKG}/src"
  crates/reuben-macros/src
  crates/reuben-contract/src
  crates/reuben-pattern/src
  crates/reuben-midi-file/src
  crates/reuben-api/src
)
# Version-locked fixtures the harness embeds via `include_str!`. Swapped with `src/` so each
# side reads JSON valid for its own engine (see header). Space-separated list of pathspecs.
# The macro workload froze into benches/fixtures/ at the library cull; that dir is swapped too
# (guarded — see swap_tree), while the harness code in `benches/` stays deliberately unswapped.
FIXTURES="instruments"
BENCH_FIXTURES="crates/${PKG}/benches/fixtures"
# Build config swapped with `src/` so a codegen-config perf change is A/B'd, not applied to both
# sides (see header). Codegen only — never the toolchain or lockfile. Space-separated pathspecs.
BUILD_CONFIG=".cargo/config.toml"
# Everything swap_tree moves, and so everything the preflight guards: one list, so a path cannot be
# swapped without being guarded. `$BENCH_FIXTURES` is the one member a ref may lack (see swap_tree).
SWAP_SET=("${SRC[@]}" $FIXTURES $BUILD_CONFIG "$BENCH_FIXTURES")
SUMMARY="${GITHUB_STEP_SUMMARY:-/dev/stdout}"
FAIL_PCT=10
WARN_PCT=3
# Construct-layer growth factor: the Ir ratio between consecutive benched node counts, which
# double. A build that is linear in node count lands at 2.0; the superlinear build this gate was
# written against landed at 2.9–3.5. The gap between 2.0 and the limit is room for the *fixed*
# per-build cost (registry construction, document parse) that makes the small end of a sweep
# cheaper than proportional — not room for a per-node scan, which blows straight past it.
FAIL_GROWTH=2.4
WARN_GROWTH=2.2

# Persisted trend (layer 1). The gate only ever compares HEAD to its parent and then
# discards the numbers (they survive only in this job's step summary). We additionally harvest
# HEAD's absolute instruction count per benched case into a JSONL record; a downstream job
# (push-to-main only) appends it to the `bench-history` branch so a cross-commit trend can be read
# with a single `git show`. Harvesting is best-effort and never affects the gate verdict.
RECORD="${GITHUB_WORKSPACE:-$PWD}/bench-history-record.jsonl"
: >"$RECORD"
# HEAD identity is stable across the src/ swaps this script performs (only the worktree moves, never
# the commit), so resolve it once. Committer date is deterministic — a sortable trend key.
H_SHA="$(git rev-parse --short HEAD 2>/dev/null || echo unknown)"
H_FULL="$(git rev-parse HEAD 2>/dev/null || echo unknown)"
H_DATE="$(git show -s --format=%cI HEAD 2>/dev/null || echo unknown)"

note() { printf '%s\n' "$*" >>"$SUMMARY"; }
# Like note(), but ALSO writes to the streaming job log when $SUMMARY is the GitHub step-summary file
# (a file, invisible in the live log). This is how the concise Ir Δ% summary reaches a reader watching
# the raw CI log, not the rendered summary tab. Locally $SUMMARY is already stdout, so the guard avoids
# double-printing.
both() { note "$1"; [ -n "${GITHUB_STEP_SUMMARY:-}" ] && printf '%s\n' "$1"; }
run_bench() { local bench="$1"; shift; cargo bench -p "$PKG" --features "$FEATURES" --bench "$bench" -- "$@"; }
# Swap the baseline snapshot — source closure + fixtures + build config, together — to ref $1
# ("$BASE_SHA" for the baseline run, "HEAD" to restore the PR tree). One definition of the swap set so
# the call sites can't drift; the bench harness (`benches/`) is deliberately NOT in it (header).
# benches/fixtures/ (the frozen macro workload) IS swapped, but only when the target ref carries the
# dir — a baseline predating the library cull has no such path. When the ref lacks it, HEAD's copy
# stays in place: those fixture bytes are the pre-cull instruments/ documents verbatim, valid for the
# older engine.
#
# The restore to HEAD is `--no-overlay`: it makes the swapped paths match HEAD exactly, deleting any
# file HEAD lacks from the working tree and the index. The default overlay mode only adds and
# overwrites, so a file the baseline has and HEAD deleted would stay behind, staged, after every run.
# The swap TO the baseline stays an overlay on purpose: files only HEAD has remain in place for the
# baseline build. In `src/` they are inert (no `mod` at the baseline names them), and in the fixture
# dirs they are what lets HEAD's harness `include_str!` a workload the PR adds — dropping them would
# turn that layer into a compile-failure skip. The overlay also keeps git's fail-before-write on a
# pathspec the ref lacks, which swap_tree's hard-fail relies on; no-overlay would delete that path
# instead.
#
# The overlay has one cost: reuben-codegen-check's build script generates code for every document in
# `instruments/` and the bench fixtures, and fails the build on one the engine under build cannot
# load. A document the PR adds in a format newer than the baseline engine would therefore fail every
# layer's baseline build, since that crate is a bench dev-dependency. The baseline builds run with
# REUBEN_CODEGEN_SKIP_UNLOADABLE set, under which the build script leaves such a document out with a
# `cargo:warning`; every workload the baseline can load is still built and compared. The HEAD builds
# run without it, so there the build script stays strict.
checkout_swap_set() {
  local ref="$1" p paths=()
  for p in "${SWAP_SET[@]}"; do
    if [ "$p" = "$BENCH_FIXTURES" ] && ! git cat-file -e "${ref}:${p}" 2>/dev/null; then
      continue
    fi
    paths+=("$p")
  done
  local mode=--overlay
  [ "$ref" = HEAD ] && mode=--no-overlay
  git checkout "$mode" "$ref" -- "${paths[@]}"
}
swap_tree() {
  # Hard-fail on a checkout that did not happen. `missing_at` below screens the one predictable
  # cause (a crate the baseline predates), but ANY failure here — a permission, a pathspec typo —
  # leaves the tree at HEAD, and the caller would then bench HEAD against itself and report 0% for
  # every case. There is no `set -e` in this script, so silence is the default; a snapshot that did
  # not apply must stop the gate rather than green it. A dirty path is NOT such a failure: this
  # checkout overwrites it without complaint, which is why the script refuses a dirty swap set up
  # front.
  if ! checkout_swap_set "$1"; then
    printf '::error title=Baseline snapshot failed::could not check out the source closure at %s — the gate would otherwise compare HEAD against itself and report no regression\n' "$1"
    exit 1
  fi
}
# Put the swap set back at HEAD however the script ends. Without it, a Ctrl-C or kill between a swap
# and its restore leaves the baseline in the working tree and the index, and the next run's preflight
# would refuse over what looks like the user's own changes. Restoring is a no-op on a tree already at
# HEAD, so the normal exits pay nothing for it.
restore_head_on_exit() {
  if ! checkout_swap_set HEAD; then
    printf '::error title=Swap set not restored::the swap set may still hold the baseline — run: git checkout --no-overlay HEAD -- %s\n' "${SWAP_SET[*]}" >&2
  fi
}

# The first SRC path absent at ref $1, or empty when the ref carries all of them.
#
# The baseline checkout writes nothing when the ref lacks a swapped path, and swap_tree then stops
# the whole gate — the alternative is a run that "compares" HEAD against itself and reports 0% for every
# case, a green gate measuring nothing. A PR that adds a crate to the closure hits that by
# construction, because the baseline has no such directory, so it is screened here first and only
# the comparison is skipped, with a note, instead of the whole gate failing.
missing_at() {
  local ref="$1" p
  for p in "${SRC[@]}"; do
    git cat-file -e "${ref}:${p}" 2>/dev/null || { printf '%s' "$p"; return; }
  done
}

# Accumulates one consolidated row per benched case ("| layer | case | Ir Δ% | icon |") across both
# layers, emitted as a single at-a-glance table after all layers run (see end of file).
declare -a SUM_ROWS=()

# Harvest HEAD's absolute Ir per case from a captured compare-run log into $RECORD (one JSON object
# per case). Parses the human-readable gungraun output, not --save-summary JSON: the text format is
# stable within a gungraun minor line. A breached case still prints its normal `Instructions:` line,
# which is what records it; the "Performance has regressed: Instructions (base -> head)" line after it
# is a fallback for a case whose normal line is missing.
# A case header ends in `<setup>("<workload>"))` — gungraun wraps the whole description in one more
# pair of parentheses — and the workload id is the clean case name (e.g. add_f32_signal vs
# add_f32_value). Summary-section headers end in `:` and are ignored, so each case records once.
#
# A layer whose bench args are NOT string literals renders `<bench id>:(<setup>(<args>))` with nothing
# quoted, and the workload rule above skips it silently — which is how the construct layer's first
# run harvested nothing at all while every other part of the gate reported green. The second header
# rule takes the **bench id** for those. The two rules are kept separate rather than unified so the
# macro/micro layers keep keying their history on the workload exactly as before: those case names
# are matched against the baseline and against the `bench-history` series, and re-keying them to
# their bench ids would orphan every point already recorded.
#
# That rule strips the leading `a::b::c ` path to reach the id, anchored at the START of the line —
# NOT back from the last space. gungraun renders the args with `TokenStream::to_string`, which puts a
# space after each comma, so a bench taking two args renders `id:(setup(1024, 2))` and a
# strip-to-last-space yields the case name `2))`. That name is silently dropped by the scaling gate
# and is exactly the malformed record the dashboard has to survive.
#
# The compare run is captured with CARGO_TERM_COLOR=always (the job log is colored for humans), so the
# captured text carries ANSI SGR escapes — `\e[0m` trails the case header (breaking the `("...")$`
# anchor) and `\e[1m` sits between `Instructions:` and the digits (breaking the count pattern). Both
# silently defeated every match, so harvesting produced an empty record and nothing was ever appended.
# The first rule strips SGR sequences from every line before the parsers see it; `[[:cntrl:]]` matches
# the ESC byte portably (mawk on the runner has no `\e`/`\x1b` regex escape).
harvest_history() {
  local bench="$1" log="$2" layer="${1%_iai}"
  awk -v layer="$layer" -v sha="$H_SHA" -v full="$H_FULL" -v date="$H_DATE" -v run="${GITHUB_RUN_ID:-}" '
    function emit(ir){ printf "{\"sha\":\"%s\",\"commit_sha\":\"%s\",\"date\":\"%s\",\"run_id\":\"%s\",\"layer\":\"%s\",\"case\":\"%s\",\"ir\":%s}\n", sha, full, date, run, layer, cur, ir }
    { gsub(/[[:cntrl:]]\[[0-9;]*m/, "") }
    /\("[^"]+"\)+[[:space:]]*$/ { h=$0; sub(/.*\("/,"",h); sub(/"\)+[[:space:]]*$/,"",h); cur=h; have=0; next }
    /::[^[:space:]]*[[:space:]][^[:space:]]+:[^[:space:]]*\([^"]*\)[[:space:]]*$/ { h=$0; sub(/^[^[:space:]]*[[:space:]]+/,"",h); sub(/:.*/,"",h); cur=h; have=0; next }
    (cur!="" && !have && /Instructions:[[:space:]]*[0-9]+\|/) { v=$0; sub(/.*Instructions:[[:space:]]*/,"",v); sub(/\|.*/,"",v); emit(v); have=1; next }
    (cur!="" && !have && /Performance has regressed: Instructions \([0-9]+ -> [0-9]+\)/) { v=$0; sub(/.*-> /,"",v); sub(/\).*/,"",v); emit(v); have=1; next }
  ' "$log" >>"$RECORD" || true
}

note "## Perf gate — instruction counts (macro \`render_block\`, per-operator \`process\`, graph construct)"
note ""

# No usable baseline (new branch's first push, or a null/unknown SHA): run each once so the
# harness is still exercised, but there's nothing to compare against.
if [ -z "$BASE_SHA" ] || ! git cat-file -e "${BASE_SHA}^{commit}" 2>/dev/null; then
  note "_No usable baseline ref — ran benches once, no comparison._"
  for b in "${BENCHES[@]}"; do run_bench "$b" || true; done
  exit 0
fi

# Refuse to run while the swaps would overwrite anything that is not at HEAD. The checkout rewrites
# the working tree AND the index at every swapped path with no prompt; unstaged and untracked edits
# were never objects, so neither the reflog nor fsck can bring them back. Refusing loses nothing,
# because the PR side is restored from HEAD too — the gate never measured those edits.
#   - status: staged, unstaged and untracked changes.
#   - index flags: status cannot see an edit to a file marked assume-unchanged or skip-worktree
#     (`git ls-files -v` tags those with a lowercase letter or `S`), and the checkout overwrites it.
#   - ignored files: status hides them too, and one sitting at a path the baseline tracks is
#     overwritten by the baseline swap and then deleted by the no-overlay restore.
# CI checks out a fresh tree, so none of these can trip there; they only ever stop a hand run.
dirty="$(git status --porcelain --untracked-files=all -- "${SWAP_SET[@]}")"
flagged="$(git ls-files -v -- "${SWAP_SET[@]}" | grep -E '^([a-z]|S) ')"
ignored="$(LC_ALL=C comm -12 \
  <(git ls-tree -r --name-only "$BASE_SHA" -- "${SWAP_SET[@]}" | LC_ALL=C sort) \
  <(git ls-files --others --ignored --exclude-standard -- "${SWAP_SET[@]}" | LC_ALL=C sort))"
if [ -n "$dirty" ]; then
  printf '::error title=Uncommitted changes in the swap set::perf-gate.sh checks these paths out from git and would overwrite the changes below. Commit or stash first — the gate benches HEAD, not the working tree.\n%s\n' "$dirty" >&2
fi
if [ -n "$flagged" ]; then
  printf '::error title=Hidden changes in the swap set::these paths are marked assume-unchanged (lowercase tag) or skip-worktree (S), so git status cannot vouch for them and the swap would overwrite them. Clear the flag with git update-index --no-assume-unchanged / --no-skip-worktree, then commit or stash.\n%s\n' "$flagged" >&2
fi
if [ -n "$ignored" ]; then
  printf '::error title=Ignored files in the swap set::these ignored files sit at paths the baseline tracks, so the swap would overwrite them and the restore would delete them. Move them out of the tree first.\n%s\n' "$ignored" >&2
fi
if [ -n "$dirty$flagged$ignored" ]; then
  exit 2
fi

note "Baseline: \`$(git rev-parse --short "$BASE_SHA")\` · fail > ${FAIL_PCT}% · warn > ${WARN_PCT}%"
note ""

# The A/B moves only the swap set; the harness, manifests, lockfile and toolchain are HEAD's on both
# sides. So when the swap set is byte-identical across the two refs, both builds are the same binary
# and Ir is deterministic: the comparison is 0% by construction. Skip the baseline build and run, and
# run HEAD once — that still records the history point and feeds the scaling gate, which takes no
# baseline. `diff-tree` exits 0 only when nothing differs; an error reads as "differs", the safe side.
IDENTICAL=0
if git diff-tree --quiet -r "$BASE_SHA" HEAD -- "${SWAP_SET[@]}"; then
  IDENTICAL=1
  note "_The engine closure, fixtures and build config are identical to the baseline — HEAD benched once, nothing to compare._"
  note ""
fi

# PR-new operators have no baseline counterpart: the baseline commit's swapped-in src/ doesn't
# register them, so the HEAD micro harness would panic building their driver and abort the WHOLE
# micro layer — the masking bug where renaming `map` -> `map_f32_signal` (+ adding
# `map_f32_value`) skipped every operator's gate and CI stayed green. Compute those kinds as HEAD's
# micro census minus the baseline's, and hand the list to the bench via REUBEN_MICRO_BENCH_SKIP. The
# harness skips exactly these, symmetrically on BOTH the baseline and PR runs, so a brand-new operator
# is excluded from the comparison (nothing to compare it against) while every operator that existed at
# the base is still benched and gated. macro_iai ignores the var.
#
# Each side's kinds come from text, never a build: the baseline isn't built until after the swap,
# and the list decides what that build is asked to bench. `KINDS_FILE` is generated from the
# registry (`cargo run -p reuben-core --example gen_bench_census`) and held to it by a staleness
# test, so it is an exact census of each side's operators, including the generated `m::*` family
# kinds that appear nowhere in the source as literals. Lines starting with `#` are comments.
#
# A baseline older than that file falls back to scanning its `WORKLOADS` const, which back then
# named every benched kind and was held to the registry by its own forcing function. First range
# only (awk exits at the const's closing `];` at column 0): sed's restarting /a/,/b/ ranges re-open
# at every later mention of the anchor in prose, and would sweep quoted snake_case strings from the
# rest of the file into the census as phantom kinds. A baseline that has the kinds file must never
# take this path: its `WORKLOADS` lists only the recipe overrides.
KINDS_FILE="crates/${PKG}/benches/micro_kinds.txt"
kinds_from_file() { grep -E '^[a-z0-9_]+$' | LC_ALL=C sort -u; }
kinds_from_workloads() { awk '/^pub const WORKLOADS/{f=1} f&&/^\];/{exit} f{print}' | grep -oE '"[a-z0-9_]+"' | tr -d '"' | LC_ALL=C sort -u; }
head_kinds="$(kinds_from_file <"$KINDS_FILE" 2>/dev/null)"
if base_census="$(git show "${BASE_SHA}:${KINDS_FILE}" 2>/dev/null)"; then
  base_kinds="$(printf '%s\n' "$base_census" | kinds_from_file)"
else
  # Those `WORKLOADS` named the bench-only `overhead` probe by a const, which the scan cannot see,
  # so HEAD's census would otherwise list it as new and drop it from the gate.
  base_kinds="$({ git show "${BASE_SHA}:crates/${ENGINE_PKG}/src/bench_support.rs" 2>/dev/null | kinds_from_workloads; echo overhead; } | LC_ALL=C sort -u)"
fi
# A census that reads as empty is never legitimate — it means the file went missing or its format
# moved, and carrying on would hand the bench an empty skip list, so the next PR to add an operator
# panics the baseline run with `unknown operator kind`. Fail loudly here, where the message says
# what broke, rather than deep in the baseline bench run.
if [ -z "$head_kinds" ]; then
  printf '::error title=Operator census not found::read no operator kinds from %s — regenerate it with `cargo run -p reuben-core --example gen_bench_census`, or fix the scan if its format moved. An empty census silently disables the PR-new-operator skip.\n' "$KINDS_FILE"
  exit 1
fi
REUBEN_MICRO_BENCH_SKIP="$(comm -23 <(printf '%s\n' "$head_kinds") <(printf '%s\n' "$base_kinds") | paste -sd, -)"
# With no baseline run there is no baseline registry to miss a kind, so bench every one.
[ "$IDENTICAL" -eq 1 ] && REUBEN_MICRO_BENCH_SKIP=""
export REUBEN_MICRO_BENCH_SKIP
if [ -n "$REUBEN_MICRO_BENCH_SKIP" ]; then
  note "_New operators since baseline — benched but not gated (no baseline to compare): \`${REUBEN_MICRO_BENCH_SKIP}\`._"
  note ""
fi

overall_fail=0
# Bench layers with no comparable baseline. Denominator is ${#BENCHES[@]}, so ONLY per-layer skips
# belong here — the construct scaling gate is a separate check over the construct layer's output,
# not a fourth layer, and counting it here reported "4/3 layer(s) skipped".
skipped=0
# Whether the construct layer's HEAD run passed, so its records must hold what the scaling gate reads.
construct_ran=0
hard_broken=0
# A layer that ran at HEAD with nothing to compare against, and failed. It gets its own result line
# rather than the regression one.
head_unrun=0

# Per-layer outcome of the baseline pass, read by the compare pass: `ok` (a saved `base` to compare
# against), `skip` (no comparable baseline — HEAD is run but not compared, non-blocking), or `broken`
# (fails the gate). The note for a skip or a break is held until the compare pass so it lands under
# that layer's heading.
declare -A BASE_STATE=()
declare -A BASE_NOTE=()

# The documents reuben-codegen-check's build script left out of the baseline build (see
# checkout_swap_set), from a captured baseline log: each one once per gate run, as a notice and in the
# summary. Every layer's build replays the same warning, so the ones already reported are remembered.
# Leaving a document out is harmless only while no bench uses it, and this is the one place that
# records which ones the baseline did not carry.
declare -A CODEGEN_SKIPS=()
surface_codegen_skips() {
  local line esc
  esc="$(printf '\033')"
  while IFS= read -r line; do
    [ -n "${CODEGEN_SKIPS[$line]:-}" ] && continue
    CODEGEN_SKIPS[$line]=1
    printf '::notice title=Baseline build left a document out::%s\n' "$line"
    note "_Baseline build left out a document its engine cannot load: ${line}_"
    note ""
  done < <(sed "s/${esc}\[[0-9;]*m//g" "$1" | grep -o 'reuben-codegen-check@[^:]*: skipped .*' | sed 's/^[^:]*: //' | LC_ALL=C sort -u)
}

# Baseline run for one layer, over the already-swapped baseline tree: old src + fixtures, PR harness,
# saved as gungraun baseline "base".
#
# A baseline run can fail two very different ways, and conflating them is how a broken gate slips
# through green (the original masking bug). We split them by whether the bench target COMPILES:
#   - The HEAD bench HARNESS does not compile against the baseline src  => the harness postdates the
#     baseline API (e.g. the PR that introduced this layer — baseline src has no `bench_support` — or
#     a moved workload bridge). No apples-to-apples baseline exists; skip this layer, non-blocking.
#   - The bench COMPILES but the run fails  => a runtime panic/abort against an otherwise-buildable
#     baseline (a broken source swap, or a genuine breakage). NEVER skip it — fail the gate. We
#     classify on compile, not library-build, because a runtime crash (e.g. an operator missing from
#     the baseline registry) leaves the library perfectly buildable yet must still fail, not skip.
#     PR-new operators are removed from this failure mode upstream: REUBEN_MICRO_BENCH_SKIP excludes
#     them so they never reach the baseline registry lookup. A workload the harness names directly
#     (a macro fixture, the construct layer's codegen instrument) that the baseline engine cannot load
#     lands here too, and is reported broken.
#
# The run compares against nothing, so its per-case output is noise: it is captured and surfaced only
# on failure, where the compile errors or the panic matter. The one exception is the documents the
# codegen left out of the baseline build, surfaced on success as well (see surface_codegen_skips).
baseline_one() {
  local bench="$1" baselog probelog
  baselog="$(mktemp)"
  if run_bench "$bench" --save-baseline=base >"$baselog" 2>&1; then
    surface_codegen_skips "$baselog"
    rm -f "$baselog"
    BASE_STATE[$bench]=ok
    return 0
  fi
  cat "$baselog"
  rm -f "$baselog"
  # Probe exactly the compile with `--no-run` against the still-checked-out baseline src; its compile
  # errors are already in the log above, so the exit code is all we need.
  probelog="$(mktemp)"
  if ! cargo bench -p "$PKG" --features "$FEATURES" --bench "$bench" --no-run >"$probelog" 2>&1; then
    # An unsatisfied `required-features` is NOT an API gap. It means this layer never built on
    # EITHER tree, because the invocation does not enable the feature the `[[bench]]` declares —
    # and cargo signals it with the same non-zero exit as a real compile failure. Classifying it as
    # a skip is precisely how a layer reports green while never running, which is the masking the
    # runtime-crash branch below refuses for the same reason.
    if grep -q "requires the features" "$probelog"; then
      cat "$probelog"
      rm -f "$probelog"
      hard_broken=1
      overall_fail=1
      BASE_STATE[$bench]=broken
      printf '::error title=Perf layer never ran::%s declares required-features that --features %s does not enable — the gate is blind here, not skipping\n' "$bench" "$FEATURES"
      BASE_NOTE[$bench]="❌ \`$bench\`: the target declares \`required-features\` that \`--features $FEATURES\` does not enable, so it never built on either tree. **Not** a skip — the gate was not measuring this layer at all."
      return 0
    fi
    rm -f "$probelog"
    skipped=$((skipped + 1))
    BASE_STATE[$bench]=skip
    printf '::warning title=Perf layer skipped::%s HEAD bench harness does not compile against the baseline — no comparison for this layer\n' "$bench"
    BASE_NOTE[$bench]="⚠️ \`$bench\`: the HEAD bench harness does not compile against the baseline src — its harness postdates the baseline (workload API or bench bridge moved). Comparison skipped, non-blocking; HEAD is still run, to be recorded."
    return 0
  fi
  rm -f "$probelog"
  # Compiles but the run failed: a panic/abort at RUNTIME, not an API gap. New operators no longer
  # crash here (the gate skips them via REUBEN_MICRO_BENCH_SKIP), so a surviving run failure is real
  # — fail the gate. Treating a runtime crash as a skip is exactly the masking bug we are closing.
  hard_broken=1
  overall_fail=1
  BASE_STATE[$bench]=broken
  printf '::error title=Baseline bench broken::%s baseline bench compiled but failed at runtime — perf gate cannot certify no regression\n' "$bench"
  BASE_NOTE[$bench]="❌ \`$bench\`: the bench compiles against the baseline but failed at **runtime** (panic/abort) — not skipping; skipping a runtime failure is how a broken gate slips through green."
}

# PR run for one layer, over HEAD's tree. Against the saved `base` callgrind enforces the hard limit
# and exits non-zero if any case breaches it; that exit code is this layer's verdict. When the
# engine is identical to the baseline, or the layer was skipped, there is no `base`: the run only
# records HEAD's Ir (history, scaling gate), and its exit code says whether HEAD's harness ran at
# all. We `tee` the run so harvest_history can read HEAD's absolute Ir per case; PIPESTATUS[0] keeps
# the bench's own exit code (tee always exits 0).
compare_one() {
  local bench="$1"
  note "### \`$bench\`"
  note ""
  local uncompared=""
  [ "$IDENTICAL" -eq 1 ] && uncompared="engine identical to baseline"
  case "${BASE_STATE[$bench]:-}" in
    skip | broken)
      note "${BASE_NOTE[$bench]}"
      note ""
      [ "${BASE_STATE[$bench]}" = broken ] && return 0
      uncompared="no comparable baseline"
      # The list keeps two compared runs alike; with one run it would only drop the new operators.
      local -x REUBEN_MICRO_BENCH_SKIP=""
      ;;
  esac

  local layer="${bench%_iai}"
  local args=(--save-summary=json)
  [ -z "$uncompared" ] && args+=(--baseline=base --callgrind-limits="ir=${FAIL_PCT}%")
  local complog
  complog="$(mktemp)"
  run_bench "$bench" "${args[@]}" 2>&1 | tee "$complog"
  local gate_rc=${PIPESTATUS[0]}
  harvest_history "$bench" "$complog"
  rm -f "$complog"
  [ "$bench" = construct_iai ] && [ "$gate_rc" -eq 0 ] && construct_ran=1

  if [ -n "$uncompared" ]; then
    if [ "$gate_rc" -eq 0 ]; then
      SUM_ROWS+=("| ${layer} | _(${uncompared} — recorded, not compared)_ |  |  |")
    else
      SUM_ROWS+=("| ${layer} | _(${uncompared} — did not run at HEAD)_ |  | ❌ |")
      printf '::error title=Perf bench failed::%s did not run at HEAD\n' "$bench"
      note "_\`$bench\`: ❌ the bench did not run at HEAD._"
      note ""
      head_unrun=1
    fi
    return 0
  fi

  # Best-effort per-case table from this bench's saved summaries (path-scoped to the bench).
  # diff_pct is serialized as a string (callgrind event "Ir" = instructions). The jq walk is
  # position-independent so it survives schema nesting changes; if it finds nothing the callgrind
  # exit code still rules.
  local table_fail=0 parsed=0
  while IFS= read -r f; do
    id=$(jq -r '.id // .function_name // "?"' "$f" 2>/dev/null)
    pct=$(jq -r 'first(.. | objects | select(has("Ir")) | .Ir | objects | select(has("diffs")) | .diffs | objects | .diff_pct) // empty' "$f" 2>/dev/null)
    [ -z "$pct" ] && continue
    parsed=1
    # Classify only finite numbers. A skipped new operator renders an 11-instruction no-op, and gungraun
    # can serialize its diff vs a degenerate 0 baseline as "inf"/"nan" in a secondary context — the
    # authoritative callgrind compare reports it as "No change", so never let such a value drive
    # `table_fail` (which feeds the gate verdict). Non-numeric ⇒ ok.
    status=$(awk -v p="$pct" -v f="$FAIL_PCT" -v w="$WARN_PCT" 'BEGIN{
      if (p !~ /^[+-]?[0-9]/) { print "ok"; exit }
      if (p+0 >= f) print "FAIL"; else if (p+0 >= w) print "WARN"; else print "ok"}')
    case "$status" in
      FAIL) icon="❌"; table_fail=1; printf '::error title=Perf regression::%s %s Ir +%s%% (>%s%%)\n' "$bench" "$id" "$pct" "$FAIL_PCT" ;;
      WARN) icon="⚠️"; printf '::warning title=Perf creep::%s %s Ir +%s%% (>%s%%)\n' "$bench" "$id" "$pct" "$WARN_PCT" ;;
      *)    icon="✅" ;;
    esac
    # Accumulate for the single consolidated table emitted after all layers run, rather than printing
    # a separate per-layer table here.
    SUM_ROWS+=("| ${layer} | ${id} | ${pct} | ${icon} |")
  done < <(find target/gungraun -path "*${bench}*" -name summary.json 2>/dev/null)

  if [ "$parsed" -eq 0 ]; then
    SUM_ROWS+=("| ${layer} | _(parse unavailable — verdict from callgrind exit code)_ |  |  |")
  fi

  # This layer's verdict: callgrind's own limit breach OR our table classifying a >FAIL_PCT regress.
  if [ "$gate_rc" -ne 0 ] || [ "$table_fail" -ne 0 ]; then
    note "_\`$bench\`: ❌ regression over ${FAIL_PCT}%._"
    note ""
    overall_fail=1
  fi
}

# Installed only past the preflight, so a refused run never touches the tree. INT and TERM exit
# through the EXIT trap rather than straight out, which is what runs the restore on an interrupt.
trap restore_head_on_exit EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

# Two swaps per run, not two per layer. Every swap rewrites the closure's `src/`, so cargo rebuilds
# it — and under the bench profile's single codegen unit that rebuild is most of the gate's wall
# time. So every layer's baseline is saved on one baseline tree, then every layer is compared on one
# HEAD tree. gungraun keeps each bench's `base` apart, so saving all three first loses nothing.
if [ "$IDENTICAL" -eq 0 ]; then
  absent="$(missing_at "$BASE_SHA")"
  if [ -n "$absent" ]; then
    # The baseline checkout writes nothing for a path the ref lacks, and swap_tree would stop the
    # whole gate. A PR that adds a crate to the closure hits that by construction, so every layer's
    # comparison is skipped with a note instead.
    for b in "${BENCHES[@]}"; do
      skipped=$((skipped + 1))
      BASE_STATE[$b]=skip
      printf '::warning title=Perf layer skipped::%s baseline has no %s — no comparable snapshot, so this layer is not compared\n' "$b" "$absent"
      BASE_NOTE[$b]="⚠️ \`$b\`: the baseline ref carries no \`$absent\` (a crate this PR adds), so no baseline snapshot can be built. Comparison skipped, non-blocking; HEAD is still run, to be recorded."
    done
  else
    swap_tree "$BASE_SHA"
    # Baseline builds only: see checkout_swap_set.
    export REUBEN_CODEGEN_SKIP_UNLOADABLE=1
    for b in "${BENCHES[@]}"; do baseline_one "$b"; done
    unset REUBEN_CODEGEN_SKIP_UNLOADABLE
    swap_tree HEAD
  fi
fi
for b in "${BENCHES[@]}"; do compare_one "$b"; done

# Growth-factor gate for the construct layer — the check the baseline comparison structurally
# cannot make (see header). Reads the absolute Ir the compare run already harvested into $RECORD,
# pairs each benched case with the one at twice its node count, and fails when doubling the
# document costs more than FAIL_GROWTH times the instructions. No baseline is involved:
# superlinearity is a property of THIS commit, so a PR that merely inherits it is as red as the
# one that introduced it — which is the point, since a gate that only ever compares to yesterday
# will happily hold a quadratic build steady forever.
scaling_gate() {
  local rows harvested
  # How many construct records reached $RECORD at all, for the message when no pair forms. If the
  # layer's HEAD run passed, no pair means a parse hole or a renamed case id — a gate checking nothing
  # while reporting green, which is the masking bug this file exists to keep closed. If the run failed
  # or its baseline broke, the gate already fails for that, and this is no second failure.
  harvested="$(grep -c '"layer":"construct"' "$RECORD" 2>/dev/null || true)"
  rows="$(awk '
    { gsub(/[[:cntrl:]]\[[0-9;]*m/, "") }
    /"layer":"construct"/ {
      c=$0; sub(/.*"case":"/,"",c); sub(/".*/,"",c)
      v=$0; sub(/.*"ir":/,"",v); sub(/[^0-9].*/,"",v)
      if (c !~ /^[a-z]+_n[0-9]+$/ || v == "") next
      shape=c; sub(/_n[0-9]+$/,"",shape)
      n=c; sub(/^[a-z]+_n/,"",n)
      ir[shape,n+0]=v+0
    }
    # The benched sizes double, so a pair is (n, 2n) — found by lookup, which leaves no sort
    # order to get wrong and silently skips a size whose partner was not harvested.
    END { for (k in ir) { split(k, p, SUBSEP); n = p[2]+0
            if ((p[1], n*2) in ir && ir[p[1],n] > 0)
              printf "%s %d %.3f\n", p[1], n, ir[p[1],n*2]/ir[p[1],n] } }
  ' "$RECORD" | LC_ALL=C sort)"

  both ""
  both "## Construct scaling — Ir growth per node-count doubling (linear ⇒ 2.00, limit ${FAIL_GROWTH})"
  both ""
  both "| Shape | Nodes | Growth | Status |"
  both "|---|---:|---:|:---:|"
  if [ -z "$rows" ]; then
    both "| _(${harvested:-0} construct records, no size pair among them — growth not checked)_ |  |  |  |"
    both ""
    if [ "$construct_ran" -eq 0 ]; then
      printf '::warning title=Scaling gate inert::the construct run at HEAD did not pass — the growth factor was not checked this run\n'
      return 0
    fi
    overall_fail=1
    printf '::error title=Scaling gate checked nothing::the construct layer ran, but its %s harvested Ir records form no (n, 2n) pair — its output or case ids no longer parse, so the growth factor is unchecked\n' "${harvested:-0}"
    return 0
  fi
  local shape n r status icon
  while read -r shape n r; do
    status=$(awk -v r="$r" -v f="$FAIL_GROWTH" -v w="$WARN_GROWTH" 'BEGIN{
      if (r+0 >= f) print "FAIL"; else if (r+0 >= w) print "WARN"; else print "ok"}')
    case "$status" in
      FAIL) icon="❌"; overall_fail=1
            printf '::error title=Superlinear construct::%s %s -> %s nodes costs %sx the instructions (linear is 2.0, limit %s)\n' "$shape" "$n" "$((n * 2))" "$r" "$FAIL_GROWTH" ;;
      WARN) icon="⚠️"
            printf '::warning title=Construct scaling creep::%s %s -> %s nodes costs %sx the instructions (linear is 2.0)\n' "$shape" "$n" "$((n * 2))" "$r" ;;
      *)    icon="✅" ;;
    esac
    both "| ${shape} | ${n} → $((n * 2)) | ${r} | ${icon} |"
  done <<<"$rows"
  both ""
}

# Consolidated low-detail summary: just Ir Δ% per case across both layers, in one place. The runner's
# full per-case detail (cache hits, cycles) stays in the job log for the PR-vs-baseline compare; this
# is the at-a-glance "did anything move, and by how much" table. `both` so it lands in the streaming
# job log too, not only the GitHub step-summary tab.
both ""
both "## Summary — instruction count Δ% by case"
both ""
both "| Layer | Case | Ir Δ% | Status |"
both "|---|---|---:|:---:|"
if [ "${#SUM_ROWS[@]}" -eq 0 ]; then
  both "| _(no cases parsed — verdict from callgrind exit codes above)_ |  |  |  |"
else
  for row in "${SUM_ROWS[@]}"; do both "$row"; done
fi
both ""

scaling_gate

# A baseline bench that COMPILED but failed at runtime (vs. a harness that merely postdates the
# baseline API) is fatal — the gate could not certify "no regression," and silently passing it is the
# masking bug we are closing.
if [ "$hard_broken" -ne 0 ]; then
  both "**Result: baseline bench failed to run — perf gate could not run a comparison. Not a pass.**"
  exit 1
fi

if [ "$head_unrun" -ne 0 ]; then
  if [ "$IDENTICAL" -eq 1 ] || [ "$skipped" -eq "${#BENCHES[@]}" ]; then
    both "**Result: ❌ a bench did not run at HEAD — nothing was compared. Not a pass.**"
  else
    both "**Result: ❌ a bench did not run at HEAD. Not a pass.**"
  fi
  [ "$overall_fail" -ne 0 ] && both "**Other checks failed too — see the errors above.**"
  exit 1
fi

if [ "$overall_fail" -ne 0 ]; then
  both "**Result: ❌ regression over ${FAIL_PCT}%, or construct scaling over ${FAIL_GROWTH}x per doubling or unchecked.**"
  exit 1
fi
if [ "$skipped" -ne 0 ]; then
  both "**Result: ✅ within ${FAIL_PCT}% — but ${skipped}/${#BENCHES[@]} layer(s) skipped (partial coverage).**"
  exit 0
fi
if [ "$IDENTICAL" -eq 1 ]; then
  both "**Result: ✅ engine identical to the baseline — no comparison to make.**"
  exit 0
fi
both "**Result: ✅ within ${FAIL_PCT}%.**"
exit 0
