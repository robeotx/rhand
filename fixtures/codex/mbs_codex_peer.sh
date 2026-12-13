#!/bin/sh
# Scripted codex app-server wire peer for crates/rhand-cli/tests/e2e_mailbox_codex_honesty.rs
# (MBS-H1). Constructed, not a capture: the native responses it sends after the prompt turn
# (a `{"id":N}` reply with no result and no error, or JSON-RPC errors to `turn/start`) cannot
# be produced by the real codex on demand. Every line it emits is in the codex 0.163.0 shape
# of the real captures in this directory (app-server-q4b-steer-interrupt.wire.jsonl).
#
# Invoked by rhand as `<this> app-server --listen stdio:// ...`. Env:
#   MBS_DIR   barrier dir: `ready` is touched after the prompt turn's response; the prompt turn
#             completes (answer OLD) only once `release` exists. No timed ordering.
#   MBS_CASE  what every later `turn/start` gets:
#             missing_result     -> {"id":N}
#             empty_result       -> {"id":N,"result":{}}
#             reject_twice       -> a JSON-RPC error, every time
#             reject_then_accept -> an error the first time, then a real turn answering NEW
#             accept             -> a real turn answering NEW
#             early_response     -> same, but item/end notifications precede the RPC reply
#                                   (ordering cannot be triggered reliably with real Codex)
#             old_completion     -> turn t2 starts, says "T2 PARTIAL", completes `failed`;
#                                   then t1's `completed` is repeated (MBD-H1)
#             wrong_steer_turn   -> a `turn/steer` is answered naming turn t9 (MBD-M1)
#             reused_start       -> the later `turn/start` is answered naming t1 again (MBE-M1)
# rhand reads the harness version before spawning the run.
[ "$1" = --version ] && { echo "mbs-codex-peer 0.0.0 (constructed)"; exit 0; }
[ "$1" = app-server ] || { echo "mbs_codex_peer: expected app-server, got: $*" >&2; exit 2; }
D="$MBS_DIR"
starts=0
emit() { printf '%s\n' "$1"; }
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  method=$(printf '%s' "$line" | sed -n 's/.*"method":"\([^"]*\)".*/\1/p')
  cid=$(printf '%s' "$line" | sed -n 's/.*"clientUserMessageId":"\([^"]*\)".*/\1/p')
  case "$method" in
    initialize) emit "{\"id\":$id,\"result\":{\"userAgent\":\"mbs-peer\"}}" ;;
    thread/start|thread/resume) emit "{\"id\":$id,\"result\":{\"thread\":{\"id\":\"T1\"}}}" ;;
    turn/start)
      starts=$((starts+1))
      if [ "$starts" = 1 ]; then
        emit "{\"id\":$id,\"result\":{\"turn\":{\"id\":\"t1\",\"items\":[],\"status\":\"inProgress\",\"error\":null}}}"
        : > "$D/ready"
        while [ ! -e "$D/release" ]; do sleep 0.01; done
        emit '{"method":"item/completed","params":{"threadId":"T1","turnId":"t1","item":{"type":"agentMessage","id":"a1","text":"OLD","phase":"final_answer"}}}'
        emit '{"method":"turn/completed","params":{"threadId":"T1","turn":{"id":"t1","items":[],"status":"completed","error":null}}}'
        continue
      fi
      ok=0
      case "$MBS_CASE" in
        missing_result) emit "{\"id\":$id}" ;;
        empty_result) emit "{\"id\":$id,\"result\":{}}" ;;
        reject_twice) emit "{\"id\":$id,\"error\":{\"code\":-32600,\"message\":\"cannot start turn\"}}" ;;
        reject_then_accept)
          if [ "$starts" = 2 ]; then
            emit "{\"id\":$id,\"error\":{\"code\":-32600,\"message\":\"cannot start turn\"}}"
          else ok=1; fi ;;
        accept|early_response) ok=1 ;;
        reused_start) emit "{\"id\":$id,\"result\":{\"turn\":{\"id\":\"t1\",\"items\":[],\"status\":\"inProgress\",\"error\":null}}}" ;;
        old_completion)
          emit "{\"id\":$id,\"result\":{\"turn\":{\"id\":\"t2\",\"items\":[],\"status\":\"inProgress\",\"error\":null}}}"
          emit '{"method":"item/completed","params":{"threadId":"T1","turnId":"t2","item":{"type":"agentMessage","id":"a2","text":"T2 PARTIAL","phase":"final_answer"}}}'
          emit '{"method":"turn/completed","params":{"threadId":"T1","turn":{"id":"t2","items":[],"status":"failed","error":{"message":"T2 failed"}}}}'
          emit '{"method":"turn/completed","params":{"threadId":"T1","turn":{"id":"t1","items":[],"status":"completed","error":null}}}' ;;
        *) echo "mbs_codex_peer: unknown MBS_CASE '$MBS_CASE'" >&2; exit 2 ;;
      esac
      if [ "$ok" = 1 ]; then
        t="t$starts"
        [ "$MBS_CASE" = early_response ] || emit "{\"id\":$id,\"result\":{\"turn\":{\"id\":\"$t\",\"items\":[],\"status\":\"inProgress\",\"error\":null}}}"
        emit "{\"method\":\"item/started\",\"params\":{\"threadId\":\"T1\",\"turnId\":\"$t\",\"item\":{\"type\":\"userMessage\",\"id\":\"u$starts\",\"clientId\":\"$cid\",\"content\":[{\"type\":\"text\",\"text\":\"second\",\"text_elements\":[]}]}}}"
        emit "{\"method\":\"item/completed\",\"params\":{\"threadId\":\"T1\",\"turnId\":\"$t\",\"item\":{\"type\":\"agentMessage\",\"id\":\"a$starts\",\"text\":\"NEW\",\"phase\":\"final_answer\"}}}"
        emit "{\"method\":\"turn/completed\",\"params\":{\"threadId\":\"T1\",\"turn\":{\"id\":\"$t\",\"items\":[],\"status\":\"completed\",\"error\":null}}}"
        [ "$MBS_CASE" != early_response ] || emit "{\"id\":$id,\"result\":{\"turn\":{\"id\":\"$t\",\"items\":[],\"status\":\"inProgress\",\"error\":null}}}"
      fi ;;
    turn/steer)
      case "$MBS_CASE" in
        wrong_steer_turn) emit "{\"id\":$id,\"result\":{\"turnId\":\"t9\"}}" ;;
        *) emit "{\"id\":$id,\"error\":{\"code\":-32600,\"message\":\"no active turn to steer\"}}" ;;
      esac ;;
  esac
done
exit 0
