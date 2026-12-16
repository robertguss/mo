#!/bin/sh
# The axiom audit for Mo Core proofs. Run after `lake build MoCore`.
#
# Checks:
#   1. Every .lean file under formal/MoCore/ is imported (directly or transitively) by formal/MoCore.lean.
#   2. Every theorem in formal/MoCore/Saved.lean and formal/MoCore/Verdict.lean has a pinned
#      `#guard_msgs in #print axioms` citing only `propext`, `Classical.choice`, and `Quot.sound`.
#   3. No file in formal/MoCore/ or formal/MoCore.lean contains proof escape hatches
#      (`sorry`, `native_decide`, `axiom`, `opaque`, `unsafe`, `@[extern`, `implemented_by`).
#   4. Lean's kernel `Lean.collectAxioms` verifies every theorem across all MoCore modules
#      (asserting >= 250 theorems, zero axioms/unsafe/@[extern] in MoCore, and every
#      theorem's axiom set is a subset of {propext, Classical.choice, Quot.sound}).
#   5. Two negative controls prove planted `sorry`s fail both Verdict.lean pins and AuditAxioms.lean.
set -eu

for elan_home in "${ELAN_HOME:-}" /opt/elan "$HOME/.elan"; do
    if [ -n "$elan_home" ] && [ -x "$elan_home/bin/lake" ]; then
        export ELAN_HOME="$elan_home"
        export PATH="$elan_home/bin:$PATH"
        break
    fi
done

pinned_files="formal/MoCore/Saved.lean formal/MoCore/Verdict.lean"
allowed="propext Classical.choice Quot.sound"

pins_complete() {
    missing=0
    for name in $(sed -n 's/^theorem \([A-Za-z0-9_]*\).*/\1/p' "$1"); do
        if ! grep -qx "#guard_msgs in #print axioms $name" "$1"; then
            echo "error: $1: theorem $name has no pinned #print axioms" >&2
            missing=1
        fi
    done
    return $missing
}

pins_allowed() {
    bad=0
    for axiom in $(sed -n "s/^info: '.*' depends on axioms: \[\(.*\)\]\$/\1/p" "$1" | tr -d ',' |
        tr ' ' '\n' | sort -u); do
        case " $allowed " in
        *" $axiom "*) ;;
        *)
            echo "error: $1: a pinned #print axioms lists $axiom" >&2
            bad=1
            ;;
        esac
    done
    return $bad
}

no_escape_hatches() {
    if grep -nwE 'sorry|native_decide' "$1" >&2 ||
        grep -nE '^[[:space:]]*(private[[:space:]]+|protected[[:space:]]+)?(axiom|opaque|unsafe)[[:space:]]' "$1" >&2 ||
        grep -nE '@\[extern\b|\bimplemented_by\b' "$1" >&2; then
        echo "error: $1: contains a proof escape hatch (sorry, native_decide, axiom, opaque, unsafe, @[extern, or implemented_by)" >&2
        return 1
    fi
}

for f in $pinned_files; do
    pins_complete "$f"
    pins_allowed "$f"
done

all_lean_files=$(find formal/MoCore -name '*.lean' | sort)
for f in formal/MoCore.lean $all_lean_files; do
    no_escape_hatches "$f"
done

tree=$(mktemp -d)
trap 'rm -rf "$tree"' EXIT
trap 'exit 1' HUP INT TERM

module_list=""
module_count=0
for f in $all_lean_files; do
    mod=$(printf '%s\n' "$f" | sed 's|^formal/||; s|\.lean$||; s|/|.|g')
    if [ -n "$module_list" ]; then
        module_list="$module_list, \`$mod"
    else
        module_list="\`$mod"
    fi
    module_count=$((module_count + 1))
done

write_audit_body() {
    cat <<EOF
import Lean
import MoCore

open Lean

private def expectedModules : List Name := [$module_list]

private def allowedAxioms : List Name := [\`propext, \`Classical.choice, \`Quot.sound]

private def runAudit : MetaM Unit := do
  let env ← getEnv
  let imported := env.header.moduleNames
  for m in expectedModules do
    if !imported.contains m then
      throwError s!"module {m} under formal/MoCore/ is not imported by MoCore.lean"
  let moIdxSet : Std.HashSet Nat := Id.run do
    let mut s : Std.HashSet Nat := {}
    for i in [:imported.size] do
      let m := imported[i]!
      if m == \`MoCore || (\`MoCore).isPrefixOf m then
        s := s.insert i
    return s
  let mut checked : Nat := 0
  let mut bad : Array String := #[]
  let entries := env.constants.fold (init := #[]) fun acc name cinfo => acc.push (name, cinfo)
  for (name, cinfo) in entries do
    let inMoCore := match env.getModuleIdxFor? name with
      | some idx => moIdxSet.contains idx.toNat
      | none => true
    if !inMoCore then
      continue
    match cinfo with
    | .axiomInfo _ =>
      bad := bad.push s!"{name}: declares an axiom inside MoCore"
    | .thmInfo _ =>
      checked := checked + 1
      let axioms ← collectAxioms name
      for ax in axioms do
        if !allowedAxioms.contains ax then
          bad := bad.push s!"{name}: disallowed axiom {ax}"
    | _ => pure ()
    if cinfo.isUnsafe then
      bad := bad.push s!"{name}: unsafe declaration inside MoCore"
    if isExtern env name then
      bad := bad.push s!"{name}: @[extern] declaration inside MoCore"
  if checked < 250 then
    throwError s!"expected at least 250 MoCore theorems, audited only {checked}"
  if !bad.isEmpty then
    let msg := String.intercalate "\n" bad.toList
    throwError s!"Lean axiom audit failed:\n{msg}"
  IO.println s!"Lean kernel audit: {checked} theorems across {expectedModules.length} MoCore modules use only propext, Classical.choice, Quot.sound"
EOF
}

audit="$tree/AuditAxioms.lean"
write_audit_body >"$audit"
printf '\n#eval runAudit\n' >>"$audit"

if ! (cd formal && lake env lean "$audit") >"$tree/audit.out" 2>&1; then
    echo "error: Lean kernel axiom audit failed:" >&2
    cat "$tree/audit.out" >&2
    exit 1
fi
cat "$tree/audit.out"

poison="$tree/PoisonAudit.lean"
write_audit_body >"$poison"
cat <<'EOF' >>"$poison"

theorem MoCore.auditPoison : False := by
  sorry

#eval runAudit
EOF

if (cd formal && lake env lean "$poison") >"$tree/poison.out" 2>&1; then
    echo "error: AuditAxioms.lean accepted a poisoned sorry theorem" >&2
    cat "$tree/poison.out" >&2
    exit 1
fi
if ! grep -q "MoCore.auditPoison: disallowed axiom sorryAx" "$tree/poison.out"; then
    echo "error: AuditAxioms.lean failed without reporting sorryAx on MoCore.auditPoison:" >&2
    cat "$tree/poison.out" >&2
    exit 1
fi

planted="$tree/Verdict.lean"
awk '
    /^theorem verdict_verified_iff / { inside = 1 }
    inside == 1 && /:= by$/ { print; print "  sorry"; inside = 2; planted = 1; next }
    inside == 2 && /^$/ { inside = 0 }
    inside == 2 { next }
    { print }
    END { exit planted ? 0 : 1 }
' formal/MoCore/Verdict.lean >"$planted" || {
    echo 'error: could not plant sorry in verdict_verified_iff in formal/MoCore/Verdict.lean' >&2
    exit 1
}
if (cd formal && lake env lean "$planted") >"$tree/out" 2>&1; then
    echo 'error: Verdict.lean with a planted sorry compiled' >&2
    exit 1
fi
for name in verdict_verified_iff verdict_not_verified_of_not_reproduced; do
    if ! grep -q "^+ info: 'MoCore.Verdict.$name' depends on axioms: \[.*sorryAx.*\]" "$tree/out"; then
        echo "error: the planted sorry was not reported for $name; lean said:" >&2
        cat "$tree/out" >&2
        exit 1
    fi
done
if no_escape_hatches "$planted" 2>/dev/null; then
    echo 'error: the escape-hatch scan missed the planted sorry' >&2
    exit 1
fi
sed "s/^\(info: 'MoCore.Verdict.verdict_verified_iff' depends on axioms: \[.*\)\]\$/\1, sorryAx]/" \
    "$planted" >"$tree/repinned.lean"
if pins_allowed "$tree/repinned.lean" 2>/dev/null; then
    echo 'error: the allowed-axioms scan accepted a pin listing sorryAx' >&2
    exit 1
fi

echo "Lean axioms: all $module_count MoCore modules audited via Lean.collectAxioms (only $allowed); both planted-sorry negative controls failed as expected"
