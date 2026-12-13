#!/bin/sh
# Synthetic test threads must stay excluded when a later Codex session generates memories.
exec "${RHAND_TEST_CODEX_BIN:-codex}" -c memories.generate_memories=false "$@"
