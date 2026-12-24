# Input disconnect regression tests

## Windows integration check

Use Moonlight with two connected clients:

1. Hold an ordinary key, then each of Alt/Ctrl/Shift/Win, and abruptly disconnect
   the client. Check that host `GetAsyncKeyState` reports the streamed keys up
   and that typing and Explorer double-click work normally.
2. Repeat with a keybinding remap, including an ordinary key mapped to another
   ordinary key and Alt mapped to Win. Change the mapping while the key is held;
   the originally pressed host key must be released.
3. Hold each mouse button, including X1 and X2, while disconnecting. Test a drag
   using absolute input and a disconnect immediately after releasing left-click.
4. Hold controller buttons, Back (before its Home timer expires), triggers and
   both sticks off-center. Disconnect the stream, and separately unplug one
   controller while another keeps sending packets. Verify neutral state/device
   removal and no delayed Home press. Repeat for ViGEm and VHF.
5. Disconnect during a touch drag, pen contact/hover with barrel buttons, and a
   controller touchpad contact. Verify that contacts and devices are removed.
6. Hold the same key from two clients. Disconnect one; the other must retain its
   key until release. Check that another client's key-up cannot release it.
7. Repeat disconnect while capture teardown is delayed. Input cleanup should
   run before the capture joins finish. Verify healthy Alt+Tab, typing, mouse,
   controller and pen/touch use after reconnect.

# Controller feedback regressions

These harnesses slice the production code out of the host sources by marker
and compile it with fake controller slots under ASan/UBSan. `nlohmann/json`
headers are needed (`AUDIT_JSON_INCLUDE` can override the include directory).

`python3 tests/input/test_haptic_queue.py` runs the gamepad feedback mailbox
policy: stop-key coalescing behind an older effect, per-side stops surviving a
full queue, and every controller's state keys surviving a sustained haptic burst
with a bounded event backlog.

`python3 tests/input/test_vhf_feedback_drain.py` runs the control thread's
feedback drain from `stream.cpp` against the production queue with a barrier
between its readiness check and its dequeue: the drain must finish when a
controller (including the last one) retires its only queued message in that
window, when the queue stops, and it must still deliver the surviving
controller's messages in order. `--baseline` compiles `HEAD`.
