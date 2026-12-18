#!/bin/sh
# The add-on's command (app.toml: command = ["sh", "serve.sh"]): the core runs commands as argument lists, never through a shell line, so the
# program that serves is started from this file. JOB_BIN is set by the core.
exec "$JOB_BIN" _push serve
