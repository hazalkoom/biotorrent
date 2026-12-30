"""Run POSIX Bash test fixtures independently of the developer's terminal."""

import os
import signal
import subprocess


def run_bash(argv, *, cwd, env, timeout):
    """Capture a stubbed shell invocation and stop its whole group on timeout."""
    command = [argv[0], "--noprofile", "--norc", *argv[1:]]
    with subprocess.Popen(
        command, cwd=cwd, env=env, stdin=subprocess.DEVNULL, start_new_session=True,
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
    ) as child:
        try:
            stdout, stderr = child.communicate(timeout=timeout)
        except subprocess.TimeoutExpired:
            # A pipeline can leave descendants running after the parent exits.
            # Only this fixture's new session belongs to us.
            try:
                os.killpg(child.pid, signal.SIGKILL)
            except ProcessLookupError:
                # The last member exited between the timeout and the signal.
                pass
            raise
        return subprocess.CompletedProcess(command, child.returncode, stdout, stderr)
