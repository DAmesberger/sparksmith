#!/bin/sh
# Puts Sparksmith into PREFIX (default ~/.local), with its menu entry and the
# .sparksmith file type; or takes it out again. Settings and recovery files
# stay either way (README.txt names them).
#   sh install.sh [PREFIX]
#   sh install.sh --uninstall [PREFIX]
# Each file is copied beside its place and renamed over it, so a running
# Sparksmith keeps its files, and the update in the app finds the same
# places.
set -eu
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd -P)
remove=0
if [ "${1:-}" = "--uninstall" ]; then remove=1; shift; fi
prefix=${1:-"$HOME/.local"}
desktop=applications/io.sparksmith.app.desktop
files="$desktop mime/packages/io.sparksmith.app.xml icons/hicolor/scalable/apps/io.sparksmith.app.svg"

if [ "$remove" = 1 ]; then
    rm -f "$prefix/bin/sparksmith" "$prefix/bin/sparksmith-desktop" \
        "$prefix/bin/.sparksmith.old" "$prefix/bin/.sparksmith-desktop.old" \
        "$prefix/bin/.sparksmith.update" "$prefix/bin/.sparksmith-desktop.update"
    for file in $files; do rm -f "$prefix/share/$file"; done
    rm -rf "$prefix/share/sparksmith" "$prefix/share/doc/sparksmith" \
        "$prefix"/share/.sparksmith-update-*
else
    mkdir -p "$prefix/bin" "$prefix/share/doc"
    for program in sparksmith sparksmith-desktop; do
        cp "$here/bin/$program" "$prefix/bin/.$program.update"
        chmod 755 "$prefix/bin/.$program.update"
        mv -f "$prefix/bin/.$program.update" "$prefix/bin/$program"
    done
    # A whole new library: nothing of an earlier version stays in it.
    for part in sparksmith doc/sparksmith; do
        rm -rf "$prefix/share/$part.update" "$prefix/share/$part.old"
        cp -R "$here/share/$part" "$prefix/share/$part.update"
        if [ -e "$prefix/share/$part" ]; then mv "$prefix/share/$part" "$prefix/share/$part.old"; fi
        mv "$prefix/share/$part.update" "$prefix/share/$part"
        rm -rf "$prefix/share/$part.old"
    done
    for file in $files; do
        mkdir -p "$(dirname -- "$prefix/share/$file")"
        if [ "$file" = "$desktop" ]; then
            # The menu may not have PREFIX/bin on its path. The program is
            # quoted as the desktop entry specification asks: " ` $ and \
            # escaped inside the quotes, backslashes escaped again, % doubled.
            exec_path=$(printf '%s' "$prefix/bin/sparksmith-desktop" | sed \
                -e 's/\\/\\\\\\\\/g' -e 's/["`$]/\\\\&/g' -e 's/%/%%/g')
            while IFS= read -r line || [ -n "$line" ]; do
                case $line in
                    Exec=*) printf 'Exec="%s" %%f\n' "$exec_path" ;;
                    *) printf '%s\n' "$line" ;;
                esac
            done < "$here/share/$file" > "$prefix/share/$file.update"
        else
            cp "$here/share/$file" "$prefix/share/$file.update"
        fi
        mv -f "$prefix/share/$file.update" "$prefix/share/$file"
    done
fi
# Each is optional: a desktop without it has no such cache.
command -v update-mime-database >/dev/null 2>&1 && update-mime-database "$prefix/share/mime" >/dev/null 2>&1 || true
command -v update-desktop-database >/dev/null 2>&1 \
    && update-desktop-database "$prefix/share/applications" >/dev/null 2>&1 || true
if [ "$remove" = 1 ]; then
    echo "Sparksmith is removed from $prefix"
else
    echo "Sparksmith is in $prefix/bin: sparksmith-desktop (the app) and sparksmith (the command line)"
fi
