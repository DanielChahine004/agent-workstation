#!/bin/sh
# Stand-in for the claude command line, the same as the stand-in of the golden capture (compat/http/make_fixture_state.py STUB_SH):
# `auth status` prints the sign-in state; `auth login` prints a made-up sign-in link, waits for one line on stdin (the code), and
# records the sign-in unless the code contains "fail" (then it prints an error and exits without signing in). Any other call fails.
dir=$(dirname "$0")
case "$1 $2" in
  "auth status")
    if [ -f "$dir/signed_in" ]; then echo '{"loggedIn": true}'; else echo '{"loggedIn": false}'; fi ;;
  "auth login")
    echo "Open https://claude.example.invalid/oauth/authorize?code=true&client_id=fixture to sign in"
    read code
    case "$code" in
      *fail*) echo "made-up sign-in error: the code was refused" ;;
      *) touch "$dir/signed_in" ;;
    esac ;;
  *) echo "claude stub: unsupported call" >&2; exit 2 ;;
esac
