# Shared source of vmmate-d3d forwarder basenames built by scripts/build-d3d.sh
# and staged by scripts/package.sh. Source-only; Bash 3.2 compatible.
if [ -n "${BASH_SOURCE[0]:-}" ] && [ "${BASH_SOURCE[0]}" = "${0:-}" ]; then
  echo "d3d-forwarders.sh: source this file, do not execute it" >&2
  exit 2
fi

VMM_D3D_FORWARDERS_COMMON="d3d11 dxgi d3d9 d3d8 ddraw d3d12"
VMM_D3D_FORWARDERS_64="amd_fidelityfx_dx12 _nvngx nvapi64"

vmm_d3d_forwarders() {
  if [ "$#" -ne 1 ]; then
    echo "d3d-forwarders.sh: expected 1 architecture (x86_64, i686 or aarch64)" >&2
    return 2
  fi
  case "$1" in
    i686) printf '%s\n' "$VMM_D3D_FORWARDERS_COMMON" ;;
    x86_64|aarch64) printf '%s %s\n' "$VMM_D3D_FORWARDERS_COMMON" "$VMM_D3D_FORWARDERS_64" ;;
    *)
      echo "d3d-forwarders.sh: invalid architecture '$1' (must be x86_64, i686 or aarch64)" >&2
      return 2
      ;;
  esac
}

vmm_verify_staged_d3d_forwarders() {
  if [ "$#" -ne 3 ]; then
    echo "d3d-forwarders.sh: usage: vmm_verify_staged_d3d_forwarders <arch> <src_dir> <staged_dir>" >&2
    return 2
  fi
  local arch="$1" src_dir="$2" staged_dir="$3" sdir ddir fws name file src dst
  local IFS=' '
  fws=$(vmm_d3d_forwarders "$arch") || return $?
  [ -n "$fws" ] || { echo "d3d-forwarders.sh: $arch: empty forwarder list" >&2; return 1; }
  sdir=${src_dir%/}; [ -n "$sdir" ] || sdir=/
  ddir=${staged_dir%/}; [ -n "$ddir" ] || ddir=/
  if [ -z "$src_dir" ] || [ -L "$sdir" ] || [ ! -d "$src_dir" ]; then
    echo "d3d-forwarders.sh: $arch: invalid source directory '$src_dir'" >&2
    return 1
  fi
  if [ -z "$staged_dir" ] || [ -L "$ddir" ] || [ ! -d "$staged_dir" ]; then
    echo "d3d-forwarders.sh: $arch: invalid staged directory '$staged_dir'" >&2
    return 1
  fi
  for name in $fws; do
    file="$name.dll"
    src="$src_dir/$file"
    dst="$staged_dir/$file"
    if [ -L "$src" ] || [ ! -f "$src" ] || [ ! -s "$src" ]; then
      echo "d3d-forwarders.sh: $arch: source $file missing, empty, symlink or non-regular" >&2
      return 1
    fi
    if [ -L "$dst" ] || [ ! -f "$dst" ] || [ ! -s "$dst" ]; then
      echo "d3d-forwarders.sh: $arch: staged $file missing, empty, symlink or non-regular" >&2
      return 1
    fi
    if ! cmp -s "$src" "$dst"; then
      echo "d3d-forwarders.sh: $arch: staged $file differs from source" >&2
      return 1
    fi
  done
  if [ "$arch" = i686 ]; then
    for name in $VMM_D3D_FORWARDERS_64; do
      file="$name.dll"
      dst="$staged_dir/$file"
      if [ -e "$dst" ] || [ -L "$dst" ]; then
        echo "d3d-forwarders.sh: $arch: unexpected 64-bit-only staged $file" >&2
        return 1
      fi
    done
  fi
  return 0
}
