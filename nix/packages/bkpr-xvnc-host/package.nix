{
  lib,
  writeShellScriptBin,
  tigervnc,
  xauth,
  font-misc-misc,
}:

(writeShellScriptBin "bkpr-xvnc-host" ''
  tool="$1"
  shift
  case "$tool" in
    Xvnc) exec ${tigervnc}/bin/Xvnc -fp ${font-misc-misc}/share/fonts/X11/misc "$@" ;;
    vncpasswd) exec ${tigervnc}/bin/vncpasswd "$@" ;;
    xauth) exec ${xauth}/bin/xauth "$@" ;;
    *) exit 64 ;;
  esac
'').overrideAttrs
  (_: {
    meta = {
      description = "Private Xvnc display tools for the Bkpr daemon";
      mainProgram = "bkpr-xvnc-host";
      platforms = lib.platforms.linux;
    };
  })
