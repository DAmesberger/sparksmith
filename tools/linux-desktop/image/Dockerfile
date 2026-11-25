# Sparksmith's Linux test desktop: a headless sway (wlroots) session at
# 1920x1080, rendered on the host GPU through /dev/dri (Mesa radeonsi/RADV;
# llvmpipe when no render node is passed), with VNC, AT-SPI, a file-chooser
# portal, screenshots and recording. Built and driven by ../bin/linux-desktop.
# Arch Linux: its glibc keeps up with nixpkgs-unstable, whose toolchain
# builds the app (the binaries need the glibc they were linked against, 2.44
# in November 2026), and its Mesa is current for the Radeon 8060S (gfx1151).
FROM archlinux:latest
LABEL dev.sparksmith.linux-desktop=1

RUN pacman -Syu --noconfirm --needed \
        sway swaybg xorg-xwayland wayvnc grim wf-recorder wtype xdotool \
        mesa vulkan-radeon vulkan-swrast vulkan-icd-loader vulkan-tools mesa-utils libglvnd \
        wayland libxkbcommon libx11 libxcursor libxi libxrandr libxrender libxext libxcb \
        dbus at-spi2-core python python-gobject glib2 python-pywayland wlr-protocols pkgconf \
        xdg-desktop-portal xdg-desktop-portal-gtk \
        adwaita-cursors ttf-dejavu noto-fonts \
        ffmpeg patchelf jq procps-ng psmisc which \
    && pacman -Scc --noconfirm \
    # sway ships with cap_sys_nice as a file capability, which Docker's
    # bounding set refuses at exec ("Operation not permitted").
    && setcap -r /usr/bin/sway

# Non-root tester with the uid/gid of the Linux host's user, so the shared
# results folder stays writable on both sides.
RUN (getent group 100 >/dev/null || groupadd --gid 100 hostusers) \
    && useradd --uid 1000 --gid 100 --create-home --shell /bin/bash tester

COPY sway.config /etc/linux-desktop/sway.config
COPY portals.conf /etc/xdg/xdg-desktop-portal/sway-portals.conf
COPY session /usr/local/bin/linux-desktop-session
COPY env.sh /etc/linux-desktop/env.sh
COPY at.py /usr/local/bin/at
COPY virtual-pointer.py /usr/local/bin/virtual-pointer
RUN chmod 0755 /usr/local/bin/linux-desktop-session /usr/local/bin/at /usr/local/bin/virtual-pointer \
    && python3 -m pywayland.scanner -o /usr/local/lib/linux-desktop/protocols \
        -i /usr/share/wayland/wayland.xml /usr/share/wlr-protocols/unstable/wlr-virtual-pointer-unstable-v1.xml

USER tester
WORKDIR /home/tester
ENV XDG_RUNTIME_DIR=/tmp/runtime-tester \
    WAYLAND_DISPLAY=wayland-1 \
    XDG_CURRENT_DESKTOP=sway \
    XDG_SESSION_TYPE=wayland \
    DBUS_SESSION_BUS_ADDRESS=unix:path=/tmp/runtime-tester/bus \
    XCURSOR_THEME=Adwaita \
    XCURSOR_SIZE=24 \
    PATH=/opt/sparksmith/bin:/usr/local/bin:/usr/bin:/bin
CMD ["/usr/local/bin/linux-desktop-session"]
