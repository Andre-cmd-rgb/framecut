# Which workspace crates build where. Sourced (bash) by scripts/remote.sh,
# .github/check-crates.sh and the Linux jobs of ci.yml and check.yml, so a new crate needs
# no list changes unless it is Windows-only. (The `check-portable` aliases in
# .cargo/config.toml are for people and keep their own lists.)
#
# Run from the repository root. Sets:
#   ALL_CRATES     every crate under crates/
#   WINDOWS_ONLY   crates that build only on Windows: kept out of the Linux job
#   PORTABLE       everything else: built, tested and linted on Linux
#   MAC_CHECKED    crates the Linux job also cross-checks for macOS (cargo check, no linking)

# Windows-only crates. A new one goes here.
WINDOWS_ONLY="fc-gpu-d3d11 fc-app fc-bench fc-export-cli fc-installer"
# Crates the macOS cross-check skips: FFmpeg's bindings can't be generated for another target
# on Linux (fc-ffmpeg and its users), and Windows-only crates other than fc-gpu-d3d11 (which
# compiles to an empty library elsewhere, so the cross-check covers it).
NOT_MAC_CHECKED="fc-ffmpeg fc-export fc-app fc-bench fc-export-cli fc-installer"

ALL_CRATES="$(cd crates && for d in */; do [ -f "$d/Cargo.toml" ] && printf '%s ' "${d%/}"; done)"
PORTABLE="" MAC_CHECKED=""
for _c in $ALL_CRATES; do
    case " $WINDOWS_ONLY " in *" $_c "*) ;; *) PORTABLE="$PORTABLE $_c" ;; esac
    case " $NOT_MAC_CHECKED " in *" $_c "*) ;; *) MAC_CHECKED="$MAC_CHECKED $_c" ;; esac
done
unset _c
ALL_CRATES="$(echo $ALL_CRATES)" PORTABLE="$(echo $PORTABLE)" MAC_CHECKED="$(echo $MAC_CHECKED)"
