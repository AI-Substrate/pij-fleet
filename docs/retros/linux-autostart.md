# Linux autostart

**magicWand:** Verify the generated service without installing or restarting it.
`bash harness/scripts/rs-systemd.sh render 1` now emits just the unit for a
temporary `.service` file and `systemd-analyze --user verify`.

**difficulties:** D-LINUX-BOOT (medium). Platform detection must be faked
alongside service commands. Both paths now run in the deployment fixture;
neither needs a real user manager. Boot and seat survival still need a live
operator window.
