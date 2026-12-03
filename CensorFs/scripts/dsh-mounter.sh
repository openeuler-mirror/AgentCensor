#!/bin/sh
# Use the trusted mounter already authorized for this DSH user.
exec sudo -n /usr/libexec/censorfs/censorfs-mounter "$@"
