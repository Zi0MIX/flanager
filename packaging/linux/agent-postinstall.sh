#!/bin/sh
# deb passes "configure" and the previous version, rpm the number of installed
# versions. A registered service must come back up; the program prints what to
# do on a new machine.
case "$1:${2-}" in
    configure: | 1:*) exec /usr/bin/flanager-agent agent install --packaged ;;
    configure:* | 2:*) exec /usr/bin/flanager-agent agent install --packaged --upgrade ;;
esac
