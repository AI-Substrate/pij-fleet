# Contended release builds on macOS

**magicWand:** Show the waiting build's stderr on a failed exit assertion.

**Difficulties:** D-SHARED-SOURCE (high). In a Bash 3.2 script, `declare -p
BASH_SOURCE` before and after `kill -0` showed the source array become empty
without a re-exec. The new test waits for the live owner diagnostic and
includes stderr on failure, so an exit code alone no longer hides this cause.
