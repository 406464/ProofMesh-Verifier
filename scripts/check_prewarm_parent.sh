#!/usr/bin/env bash
# Linux diagnostic for #57. Run from a trusted, built Mathlib checkout with
# Lean 4.36.0 and a C compiler on PATH. Example from the Mathlib root:
#   /path/to/ProofMesh-Verifier/scripts/check_prewarm_parent.sh Mathlib
# The shared runtime can start its own libuv thread even with zero Lean workers.
# Exit 2 means the single-thread prerequisite failed.
# A pass is necessary but insufficient for fork safety. Never fork here.
set -euo pipefail
[[ -d /proc/self/task ]] || { echo 'Linux procfs required' >&2; exit 1; }
case "${1:-Mathlib}" in
    Init|Mathlib.Data.Nat.Prime.Basic|Mathlib) export PROBE_MODULE="${1:-Mathlib}" ;;
    *) echo 'Expected Init, Mathlib.Data.Nat.Prime.Basic or Mathlib' >&2; exit 1 ;;
esac
tmp=$(mktemp -d)
trap 'rm -rf -- "$tmp"' EXIT
prefix=$(lean --print-prefix)
export LEAN_PATH
LEAN_PATH=$(lake env printenv LEAN_PATH)
cd "$tmp"
cat > ParentProbe.lean <<'LEAN'
import Lean
open Lean

private def threads : IO Nat := do
  return (← System.FilePath.readDir "/proc/self/task").size

@[export check_parent]
unsafe def checkParent : IO UInt32 := do
  let some mod ← IO.getEnv "PROBE_MODULE" | throw <| IO.userError "missing module"
  initSearchPath (← findSysroot)
  enableInitializersExecution
  let before ← threads
  let start ← IO.monoMsNow
  let env ← importModules #[{ module := mod.toName }] {} (loadExts := true)
  let elapsed := (← IO.monoMsNow) - start
  let after ← threads
  unless env.header.moduleNames.contains mod.toName do
    throw <| IO.userError "requested module was not loaded"
  IO.println s!"lean={Lean.versionString} module={mod} import_ms={elapsed} threads_before={before} threads_after={after}"
  return if before == 1 && after == 1 then 0 else 2
LEAN
"$prefix/bin/lean" -j1 -c ParentProbe.c ParentProbe.lean

# Match the pre-fork phase only. Lean's generated main starts a task manager
# and dispatches through lean_run_main. Neither belongs in this measurement.
cat >> ParentProbe.c <<'C'
int main(void) {
    lean_object *r = initialize_ParentProbe(1);
    lean_io_mark_end_initialization();
    if (lean_io_result_is_ok(r)) {
        lean_dec_ref(r);
        r = check_parent();
    }
    if (lean_io_result_is_error(r)) {
        lean_io_result_show_error(r);
        lean_dec_ref(r);
        return 1;
    }
    int result = lean_unbox_uint32(lean_io_result_get_value(r));
    lean_dec_ref(r);
    return result;
}
C
cc -fPIC -O1 -I"$prefix/include" ParentProbe.c -L"$prefix/lib/lean" \
    -Wl,-rpath,"$prefix/lib/lean" -lleanshared -o parent-probe
LEAN_SYSROOT="$prefix" LEAN_NUM_THREADS=0 ./parent-probe
