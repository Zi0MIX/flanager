#!/bin/sh
# Only on removal, not on upgrade.
case "$1" in
    remove | 0) exec /usr/bin/flanager-agent agent uninstall --packaged ;;
esac
