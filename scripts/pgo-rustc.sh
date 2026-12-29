#!/bin/bash
# rustc wrapper for scripts/pgo.sh gen and use builds: pins -C metadata of our workspace crates
# and verifies targeted rustc invocations carry the expected PGO flags configured by scripts/pgo.sh.
# Cargo's -C metadata hashes the package id, features, profile, target and every dependency's metadata, and
# rustc's StableCrateId (from it) is in every symbol name of the crate and in the CGU name that prefixes the
# profile name of each local function. A new dependency (vmmate-d3d-ndll gaining vmmate-d3d12 and
# vmmate-d3d9, vmmate-gpucmd gaining libc between 3db73d54d and 4b0bc9fd69) renamed 98% of d3d_ndll's
# profile, so it matched nothing. The pinned value is vmmate-pgo-<crate>-<hash of target, crate types and
# sorted features>: a function keeps its profile name while its crate keeps its name, kind and features, and
# LLVM's CFG hash still drops the counts of each function whose code changed. Only crates built from
# crates/<name>/ (cargo passes their source relative to the workspace) are pinned; registry crates keep
# cargo's value, since two versions of one crate share a crate name.
# One cargo run must never build two units under one pinned value (one StableCrateId for two different
# crates: duplicate symbols or mixed objects). Each pin is logged to <target>/pgo-pins.log with cargo's pid and
# start time and cargo's own -C metadata; a second unit under the same key in the same cargo run fails the build.
set -euo pipefail

rustc=${1:?pgo-rustc: missing rustc path}; shift
expect_mode=${VMMATE_PGO_EXPECT_MODE:-}
expect_target=${VMMATE_PGO_EXPECT_TARGET:-aarch64-apple-darwin}
expect_profile=${VMMATE_PGO_EXPECT_PROFILE:-}
expect_raw=${VMMATE_PGO_EXPECT_RAW:-}

case "$expect_mode" in
  use)
    case "$expect_profile" in
      /*) ;;
      *) echo "pgo-rustc: VMMATE_PGO_EXPECT_PROFILE must be an absolute canonical path in use mode" >&2; exit 1 ;;
    esac
    ;;
  gen)
    [ -n "$expect_raw" ] || { echo "pgo-rustc: VMMATE_PGO_EXPECT_RAW must be set in gen mode" >&2; exit 1; }
    ;;
  *)
    echo "pgo-rustc: VMMATE_PGO_EXPECT_MODE must be 'use' or 'gen' (configured by scripts/pgo.sh)" >&2
    exit 1
    ;;
esac

a=("$@")
argc=${#a[@]}
name= ws= tgt=host types= feats= out= orig= extra_fn= emits=
has_emit= has_print= has_info= has_out_file= has_pgo_gen_cfg=
prof_use_count=0 prof_use_bad=
prof_gen_count=0 prof_gen_bad=

check_codegen_opt() {
  local opt=$1 key val has_val=0
  case "$opt" in
    *=*)
      key=${opt%%=*}
      val=${opt#*=}
      has_val=1
      ;;
    *)
      key=$opt
      val=
      ;;
  esac
  key=${key//_/-}
  case "$key" in
    help) if [ "$has_val" -eq 0 ]; then has_info=1; fi ;;
    metadata) if [ "$has_val" -eq 1 ]; then orig=$val; fi ;;
    extra-filename) if [ "$has_val" -eq 1 ]; then extra_fn=$val; fi ;;
    profile-use)
      prof_use_count=$((prof_use_count + 1))
      if [ "$has_val" -ne 1 ] || [ "$val" != "$expect_profile" ]; then
        prof_use_bad=1
      fi
      ;;
    profile-generate)
      prof_gen_count=$((prof_gen_count + 1))
      if [ "$has_val" -ne 1 ] || [ "$val" != "$expect_raw" ]; then
        prof_gen_bad=1
      fi
      ;;
  esac
}

check_cfg_opt() {
  local cfg=$1
  case "$cfg" in
    feature=*) feats="$feats$cfg"$'\n' ;;
    vmmate_pgo_gen) has_pgo_gen_cfg=1 ;;
  esac
}

for ((i = 0; i < argc; i++)); do
  arg=${a[i]}
  next_ok=0
  if [ $((i + 1)) -lt "$argc" ]; then next_ok=1; fi
  case "$arg" in
    --crate-name)
      if [ "$next_ok" -eq 1 ]; then i=$((i + 1)); name=${a[i]}; fi ;;
    --crate-name=*)
      name=${arg#--crate-name=} ;;
    --target)
      if [ "$next_ok" -eq 1 ]; then i=$((i + 1)); tgt=${a[i]}; fi ;;
    --target=*)
      tgt=${arg#--target=} ;;
    --crate-type)
      if [ "$next_ok" -eq 1 ]; then i=$((i + 1)); types="$types ${a[i]}"; fi ;;
    --crate-type=*)
      types="$types ${arg#--crate-type=}" ;;
    --out-dir)
      if [ "$next_ok" -eq 1 ]; then i=$((i + 1)); out=${a[i]}; fi ;;
    --out-dir=*)
      out=${arg#--out-dir=} ;;
    --emit)
      has_emit=1
      if [ "$next_ok" -eq 1 ]; then i=$((i + 1)); emits="$emits,${a[i]}"; fi ;;
    --emit=*)
      has_emit=1
      emits="$emits,${arg#--emit=}" ;;
    -o)
      has_out_file=1
      if [ "$next_ok" -eq 1 ]; then i=$((i + 1)); fi ;;
    -o*)
      has_out_file=1 ;;
    --print)
      has_print=1
      if [ "$next_ok" -eq 1 ]; then i=$((i + 1)); fi ;;
    --print=*)
      has_print=1 ;;
    -vV|-V|--version|-h|--help|-Whelp|-Chelp|-Zhelp|--explain|--explain=*)
      has_info=1 ;;
    --cfg)
      if [ "$next_ok" -eq 1 ]; then i=$((i + 1)); check_cfg_opt "${a[i]}"; fi ;;
    --cfg=*)
      check_cfg_opt "${arg#--cfg=}" ;;
    -C|--codegen)
      if [ "$next_ok" -eq 1 ]; then i=$((i + 1)); check_codegen_opt "${a[i]}"; fi ;;
    -C*)
      check_codegen_opt "${arg#-C}" ;;
    --codegen=*)
      check_codegen_opt "${arg#--codegen=}" ;;
    crates/*/src/*.rs)
      ws=1 ;;
  esac
done

is_probe=
if [ -n "$has_info" ]; then
  is_probe=1
elif [ -n "$has_print" ] && [ -z "$out" ] && [ -z "$has_emit" ]; then
  is_probe=1
elif [ "$name" = "___" ] && [ -z "$out" ] && [ -z "$has_emit" ]; then
  is_probe=1
fi

if [ "$tgt" = "$expect_target" ] && [ -z "$is_probe" ]; then
  if [ "$expect_mode" = use ]; then
    if [ "$prof_use_count" -lt 1 ] || [ -n "$prof_use_bad" ] || [ "$prof_gen_count" -ne 0 ] || [ -n "$has_pgo_gen_cfg" ]; then
      echo "pgo-rustc: targeted $tgt invocation (${name:-<unnamed>}) missing required -Cprofile-use=$expect_profile or has conflicting PGO flags" >&2
      exit 1
    fi
  else
    if [ "$prof_gen_count" -lt 1 ] || [ -n "$prof_gen_bad" ] || [ -z "$has_pgo_gen_cfg" ] || [ "$prof_use_count" -ne 0 ]; then
      echo "pgo-rustc: targeted $tgt invocation (${name:-<unnamed>}) missing required -Cprofile-generate=$expect_raw / --cfg=vmmate_pgo_gen or has conflicting PGO flags" >&2
      exit 1
    fi
  fi
fi

if [ -n "$ws" ] && [ -n "$name" ] && [ -n "$orig" ]; then
  k=$(printf '%s\n%s\n%s' "$tgt" "$(echo $types | tr ' ' '\n' | sort -u | tr '\n' ' ')" "$(printf '%s' "$feats" | sort -u)" | shasum -a 256 | cut -c1-16)
  pin=vmmate-pgo-$name-$k
  if [ -n "$out" ]; then
    log=$(dirname "$out")/pgo-pins.log run=$PPID-$(ps -o lstart= -p $PPID | tr -d ' ')
    printf '%s %s %s\n' "$run" "$pin" "$orig" >> "$log"
    if [ "$(awk -v p="$run" -v k="$pin" '$1 == p && $2 == k {print $3}' "$log" | sort -u | wc -l)" -gt 1 ]; then
      echo "pgo-rustc: two units of $name in one cargo run share the pinned metadata $pin ($log): the pin key misses what tells them apart" >&2
      exit 1
    fi
  fi
  for ((i = 0; i < argc; i++)); do
    if [ "${a[i]}" = -C ] || [ "${a[i]}" = --codegen ]; then
      if [ $((i + 1)) -lt "$argc" ] && [[ ${a[i+1]} == metadata=* ]]; then
        a[i+1]=metadata=$pin
      fi
      i=$((i + 1))
    elif [[ ${a[i]} == -Cmetadata=* ]]; then
      a[i]=-Cmetadata=$pin
    elif [[ ${a[i]} == --codegen=metadata=* ]]; then
      a[i]=--codegen=metadata=$pin
    fi
  done
fi
is_cdylib=
case ",$(printf '%s' "$types" | tr ' ' ',')," in
  *,cdylib,*) is_cdylib=1 ;;
esac

emit_link=
if [ -z "$has_emit" ]; then
  if [ -z "$has_print" ]; then emit_link=1; fi
else
  case "$emits," in
    *,link,*) emit_link=1 ;;
  esac
fi

if [ "$expect_mode" = use ] && [ "$tgt" = "$expect_target" ] && [ -z "$is_probe" ] && \
   [ -n "$is_cdylib" ] && [ -n "$emit_link" ] && [ -n "$out" ] && [ -z "$has_out_file" ] && \
   [ -n "$name" ] && [ "$name" != "___" ]; then
  rc=0
  "$rustc" ${a[@]+"${a[@]}"} || rc=$?
  [ "$rc" -eq 0 ] || exit "$rc"
  python3 -I - "$out" "$name" "$extra_fn" "$expect_target" "$expect_profile" "${CARGO_TARGET_DIR:-}" <<'PY'
import hashlib, json, os, re, stat, sys, tempfile

out_dir, crate, extra_fn, target, profile_path, cargo_tdir = sys.argv[1:7]
if not re.match(r"^[A-Za-z0-9_]+$", crate):
    sys.stderr.write("pgo-rustc: invalid crate name for PGO proof: {!r}\n".format(crate))
    sys.exit(1)
if extra_fn and (not re.match(r"^[A-Za-z0-9_.-]+$", extra_fn) or "/" in extra_fn or ".." in extra_fn):
    sys.stderr.write("pgo-rustc: invalid extra-filename for PGO proof: {!r}\n".format(extra_fn))
    sys.exit(1)

def sha256_nofollow(path):
    fd = os.open(path, os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0))
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode):
            raise ValueError("not a regular file: {}".format(path))
        h = hashlib.sha256()
        while True:
            chunk = os.read(fd, 1024 * 1024)
            if not chunk:
                break
            h.update(chunk)
        return h.hexdigest()
    finally:
        os.close(fd)

out_abs = os.path.abspath(out_dir)
if not os.path.isdir(out_abs) or os.path.islink(out_abs):
    sys.stderr.write("pgo-rustc: invalid --out-dir for PGO proof: {}\n".format(out_dir))
    sys.exit(1)
out_real = os.path.realpath(out_abs)
tdir_real = os.path.realpath(cargo_tdir) if cargo_tdir else ""
if os.path.basename(out_abs) == "deps" and (not tdir_real or out_real != tdir_real):
    proof_dir = os.path.dirname(out_abs)
else:
    proof_dir = out_abs
if not os.path.isdir(proof_dir) or os.path.islink(proof_dir):
    sys.stderr.write("pgo-rustc: invalid proof dir: {}\n".format(proof_dir))
    sys.exit(1)
proof_dir_real = os.path.realpath(proof_dir)

if tdir_real:
    for d_real, label in ((out_real, "--out-dir"), (proof_dir_real, "proof dir")):
        if d_real != tdir_real and not d_real.startswith(tdir_real + os.sep):
            sys.stderr.write("pgo-rustc: {} escapes CARGO_TARGET_DIR ({})\n".format(label, cargo_tdir))
            sys.exit(1)

dylib_path = os.path.join(out_abs, "lib{}{}.dylib".format(crate, extra_fn))
if not os.path.lexists(dylib_path):
    sys.stderr.write("pgo-rustc: missing expected cdylib product: {}\n".format(dylib_path))
    sys.exit(1)
dylib_real = os.path.realpath(dylib_path)
if os.path.dirname(dylib_real) != out_real:
    sys.stderr.write("pgo-rustc: cdylib path escapes --out-dir: {}\n".format(dylib_path))
    sys.exit(1)

dylib_sha = sha256_nofollow(dylib_path)
prof_sha = sha256_nofollow(profile_path)

proof_path = os.path.join(proof_dir, "lib{}.dylib.pgo-proof".format(crate))
if os.path.lexists(proof_path):
    pst = os.lstat(proof_path)
    if stat.S_ISLNK(pst.st_mode) or not stat.S_ISREG(pst.st_mode):
        sys.stderr.write("pgo-rustc: refusing to overwrite non-regular proof path: {}\n".format(proof_path))
        sys.exit(1)

payload = {
    "schema": 1,
    "mode": "use",
    "target": target,
    "crate": crate,
    "dylib_sha256": dylib_sha,
    "profile_sha256": prof_sha,
}
data = json.dumps(payload, sort_keys=True, indent=1) + "\n"
fd, tmp_path = tempfile.mkstemp(prefix=".pgo-proof.", suffix=".tmp", dir=proof_dir)
try:
    try:
        fh = os.fdopen(fd, "w", encoding="utf-8")
    except Exception:
        os.close(fd)
        raise
    with fh:
        fh.write(data)
        fh.flush()
        os.fsync(fh.fileno())
    os.chmod(tmp_path, 0o644)
    os.replace(tmp_path, proof_path)
except Exception:
    try:
        os.unlink(tmp_path)
    except OSError:
        pass
    raise
PY
  exit 0
fi
exec "$rustc" ${a[@]+"${a[@]}"}
