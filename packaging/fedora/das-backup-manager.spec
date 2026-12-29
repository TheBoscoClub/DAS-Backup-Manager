Name:           das-backup-manager
Version:        0.7.25.1
Release:        1%{?dist}
Summary:        DAS backup manager with btrbk, SQLite FTS5, KDE GUI

License:        MIT
URL:            https://github.com/TheBoscoClub/DAS-Backup-Manager
Source0:        %{url}/archive/v%{version}/%{name}-%{version}.tar.gz

BuildRequires:  rust cargo cmake >= 3.25 extra-cmake-modules gcc-c++
BuildRequires:  systemd-rpm-macros
BuildRequires:  cmake(Qt6Core) cmake(Qt6Widgets) cmake(Qt6DBus)
BuildRequires:  cmake(KF6CoreAddons) cmake(KF6I18n) cmake(KF6XmlGui)
BuildRequires:  cmake(KF6ConfigWidgets) cmake(KF6ColorScheme) cmake(KF6IconThemes) cmake(KF6Crash) cmake(KF6KIO)
BuildRequires:  cmake(KF6Notifications) cmake(KF6StatusNotifierItem)
BuildRequires:  cmake(Qt6Charts)
Requires:       btrbk btrfs-progs smartmontools bash util-linux
Recommends:     s-nail mbuffer
# The GUI opens the recovery drive's console with TigerVNC's vncviewer on a UNIX socket.
Recommends:     tigervnc
# recovery-os-vm.sh provision builds its payload cdrom with xorriso.
Recommends:     xorriso
# The recovery-os-updater VM (recovery-os-vm.sh): optional, and heavy.
Suggests:       libvirt-daemon-kvm libvirt-daemon-config-network libvirt-client qemu-kvm edk2-ovmf virt-viewer ImageMagick jq
Requires:       qt6-qtbase qt6-qtcharts kf6-kcoreaddons kf6-ki18n kf6-kxmlgui
Requires:       kf6-kconfigwidgets kf6-kcolorscheme kf6-kiconthemes kf6-kcrash kf6-kio
Requires:       kf6-knotifications kf6-kstatusnotifieritem

%description
ButteredDASD manages BTRFS-based backups to DAS (Direct Attached Storage)
enclosures. Features config-driven backup orchestration via btrbk, full-text
content indexing with SQLite FTS5, and a KDE Plasma 6 GUI for browsing and
restoring files from backup snapshots.

%prep
%autosetup -n DAS-Backup-Manager-%{version}

%build
# btrdasd: CMake is told -DBUILD_INDEXER=OFF, so cargo builds it here.
# btrdasd-helper and its D-Bus, polkit and unit files are CMake's.
cargo build --release --bin btrdasd --manifest-path indexer/Cargo.toml
%cmake -DBUILD_INDEXER=OFF
%cmake_build

%install
%cmake_install
install -Dm755 indexer/target/release/btrdasd %{buildroot}%{_bindir}/btrdasd
# Shell completions: the build's own script prints them from the btrdasd just built
cmake -DBTRDASD=indexer/target/release/btrdasd -DOUT_DIR=%{_vpath_builddir}/completions \
    -P cmake/GenerateCompletions.cmake
install -Dm644 %{_vpath_builddir}/completions/btrdasd.bash %{buildroot}%{_datadir}/bash-completion/completions/btrdasd
install -Dm644 %{_vpath_builddir}/completions/_btrdasd %{buildroot}%{_datadir}/zsh/site-functions/_btrdasd
install -Dm644 %{_vpath_builddir}/completions/btrdasd.fish %{buildroot}%{_datadir}/fish/vendor_completions.d/btrdasd.fish

%preun
# bd DAS-Backup-Manager-hzxr: `btrdasd setup` writes units, timers and generated
# scripts outside the package's file list. Final removal only ($1 = 0, not an
# upgrade): run the project's own uninstall (units retired through unit_links,
# never `disable --now`). --force never removes the database; config.toml is
# kept. A failure never blocks the removal.
if [ "$1" -eq 0 ] && command -v btrdasd >/dev/null 2>&1 && [ -e /etc/das-backup/.manifest ]; then
    btrdasd setup --uninstall --force --keep-config || {
        echo "das-backup-manager: 'btrdasd setup --uninstall --force --keep-config' failed (exit 75 = a backup or scrub holds its lock)." >&2
        echo "das-backup-manager: units and timers under /etc/systemd/system may remain; remove them by hand (see docs/INSTALL.md, Uninstall)." >&2
    }
fi
exit 0

%files
%license LICENSE
%{_bindir}/btrdasd
%{_libexecdir}/btrdasd-helper
%{_bindir}/btrdasd-gui
%{_prefix}/lib/das-backup/
%{_datadir}/applications/org.theboscoclub.btrdasd-gui.desktop
%{_datadir}/kxmlgui5/btrdasd-gui/
%{_datadir}/dbus-1/system.d/org.dasbackup.Helper1.conf
%{_datadir}/dbus-1/system-services/org.dasbackup.Helper1.service
%{_datadir}/polkit-1/actions/org.dasbackup.policy
%{_unitdir}/btrdasd-helper.service
%{_datadir}/icons/hicolor/scalable/apps/btrdasd-gui.svg
%{_datadir}/knotifications6/btrdasd-gui.notifyrc
%{_mandir}/man1/btrdasd.1*
%{_datadir}/das-backup/docs/
%{_datadir}/bash-completion/completions/btrdasd
%{_datadir}/zsh/site-functions/_btrdasd
%{_datadir}/fish/vendor_completions.d/btrdasd.fish

%changelog
* Tue Dec 29 2026 TheBoscoClub <theboscoclub@users.noreply.github.com> - 0.7.25.1-1
- The Debian package and the AppImage build again: a false GCC 14 warning no longer fails the GUI's build
- The Flatpak release build no longer depends on the runner it gets
- No change to how the program behaves; 0.7.25.0 was published without its packages

* Mon Dec 28 2026 TheBoscoClub <theboscoclub@users.noreply.github.com> - 0.7.25.0-1
- RAID-1 targets are mounted only through a guard that never mounts degraded with both drives attached; btrdasd raid accept settles a split brain
- A backup no longer waits behind a scrub pass: the pass pauses and resumes; btrdasd scrub pause and scrub resume, also in the GUI
- forget and purge exit 75 when another job holds the lock
- The first backup after more than 7 days off is a warning, no longer a failure
- Another program's mount of a recovery drive is cleared by the stop policy; fwupd no longer mounts the recovery ESPs
- Recovery-drive updates can upgrade das-backup-manager itself; two drives can be updated at once
- The recovery guides render from installed templates, and local recovery documents are kept current by btrdasd docs refresh
- Reports, doctor, scrub and setup output are laid out to be read at a glance
- Security: one malformed message can no longer cut the root helper off D-Bus

* Thu Nov 12 2026 TheBoscoClub <theboscoclub@users.noreply.github.com> - 0.7.24.0-1
- Static subvolumes: read-only subvolumes somebody else made (VM pristines) are sent to the primary target as they are ([[source.static]], btrdasd backup static)
- BREAKING: manual_only, subvol set-manual/set-auto, subvol add --manual-only and the helper's SubvolSetManual are removed
- The D-Bus helper moves to zbus 6; new method RecoveryOsRecord and a Record button on the GUI's recovery panel
- btrdasd doctor reports undelivered pairs and a stale recovery OS as drift
- An unmount that could not run is no longer reported as done (backup-run.sh 4.20.1)
- The generated systemd units live in a directory of their own, linked into systemd
- Config saves splice bytes at the parser's spans: comments and unknown keys survive every save

* Sun Nov 08 2026 TheBoscoClub <theboscoclub@users.noreply.github.com> - 0.7.23.3-1
- A run's bytes sent is unknown (NULL, schema 6) when it was not measured, never 0
- A subvolume no longer backed up while it still exists is a WARN every run until restored, gone or accepted (subvol coverage accept/list)
- Scrubs run at best-effort I/O level 0, nice -20 (btrfs scrub -c 2 -n 0)
- Every report send goes through one mailer; no test build can spawn mailx

* Sat Oct 31 2026 TheBoscoClub <theboscoclub@users.noreply.github.com> - 0.7.23.2-1
- Recovery-drive update: a NIC with no carrier gets one host-side link toggle before egress
- config.toml is edited in place: unknown keys and comments survive every save; backup-scoping keys pinned
- GUI config editor shows and saves the real file; unknown keys are warned about with a nearest-key hint

* Thu Oct 22 2026 TheBoscoClub <theboscoclub@users.noreply.github.com> - 0.7.23.1-1
- Packaging: Debian control has one Suggests field; the spec lists btrdasd-gui.notifyrc
- Release workflow frees runner disk before the Flatpak build

* Tue Oct 06 2026 TheBoscoClub <theboscoclub@users.noreply.github.com> - 0.7.23.0-1
- GUI operations honoured: every ticked box reaches the helper; Run needs Snapshot or Send
- One boot-step classification on the Rust path and in backup-run.sh 4.12.0
- The boot step's input is enforced where it is read, including refusing a staging symlink
- Snapshot walk is linear rather than repeated per node
- recovery-os-vm reset-watch race fixed
- Next scheduled is never blank in the GUI

* Fri Aug 28 2026 TheBoscoClub <theboscoclub@users.noreply.github.com> - 0.7.20.0-1
- Security and correctness release from an independent review of the privilege boundary
- archive_boot no longer deletes the live @ before locating its replacement (bd 5ig)
- D-Bus helper joins the backup/scrub maintenance interlock (bd dca)
- config_path removed from 17 D-Bus methods; daemon uses the canonical path only (bd wd7)
- restore gains [restore] allowed_roots, a fail-closed traversal guard, and O_NOFOLLOW writes (bd s05)
- stream_command drains stderr concurrently; no longer deadlocks past a pipe buffer (bd az3)
- job_cancel enforces job ownership (bd h2s)
- Fail-silent cluster: btrbk counters, MountGuard::Drop, mkdir shell-outs, schedule parsers (bd 06p)

* Sat Apr 11 2026 TheBoscoClub <theboscoclub@users.noreply.github.com> - 0.7.12.2-1
- Bump to 0.7.12.2: debian Build .deb step now uses shell:bash (fixes ${var//-/\~} "Bad substitution" on dash); PKGBUILD bumped from stale 0.7.10 and gained hicolor-icon-theme dep; verified clean local Arch build

* Sat Apr 11 2026 TheBoscoClub <theboscoclub@users.noreply.github.com> - 0.7.12.1-1
- Bump to 0.7.12.1: fix debian/changelog version lag; CI now sed-patches debian changelog version at build time

* Sat Apr 11 2026 TheBoscoClub <theboscoclub@users.noreply.github.com> - 0.7.12-1
- Bump to 0.7.12: repair release-packages CI workflow end-to-end; permanent fix for 2026-03-05 DAS ESP wipe incident (render_esp_hook removed)

* Mon Mar 16 2026 TheBoscoClub <theboscoclub@users.noreply.github.com> - 0.7.11-1
- Bump to 0.7.11: GUI accelerator/progress dock/status bar fixes

* Mon Mar 16 2026 TheBoscoClub <theboscoclub@users.noreply.github.com> - 0.7.10-1
- Bump to 0.7.10: fix backup history recording from CLI and shell script

* Sat Mar 07 2026 TheBoscoClub <theboscoclub@users.noreply.github.com> - 0.7.9-1
- Bump to 0.7.9: remove Dockerfile and Docker references (incompatible with DAS backup operations)

* Sat Mar 07 2026 TheBoscoClub <theboscoclub@users.noreply.github.com> - 0.7.8-1
- Bump to 0.7.8: replace QSplitter with native dock resize for progress panel

* Sat Mar 07 2026 TheBoscoClub <theboscoclub@users.noreply.github.com> - 0.7.7-1
- Bump to 0.7.7: resizable log view (native dock resize), smart auto-scroll, non-fatal email errors, s-nail v15-compat

* Thu Mar 05 2026 TheBoscoClub <theboscoclub@users.noreply.github.com> - 0.7.6-1
- Bump to 0.7.6: email reports, btrbk.conf canonical path fix, dry-run DB fix

* Thu Mar 05 2026 TheBoscoClub <theboscoclub@users.noreply.github.com> - 0.7.5-1
- Bump to 0.7.5: source volume auto-mount, snapshot_name/target_labels config

* Thu Mar 05 2026 TheBoscoClub <theboscoclub@users.noreply.github.com> - 0.7.4-1
- Initial RPM package for Fedora
