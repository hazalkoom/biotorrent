"""Check timeout cleanup without creating a real process tree."""

import os
import signal
import subprocess
import unittest
from unittest.mock import patch

if __package__:
    from .fixture_shell import run_bash
else:
    from fixture_shell import run_bash


@unittest.skipUnless(os.name == "posix", "POSIX process groups only")
class FixtureShellTests(unittest.TestCase):
    def test_timeout_stops_the_isolated_group_and_preserves_the_timeout(self):
        for race in (None, ProcessLookupError()):
            with self.subTest(group_already_gone=bool(race)), patch.object(
                subprocess, "Popen"
            ) as launch, patch.object(os, "killpg", side_effect=race) as stop:
                child = launch.return_value.__enter__.return_value
                child.pid = 123
                timeout = subprocess.TimeoutExpired("fixture", 5)
                child.communicate.side_effect = timeout
                with self.assertRaises(subprocess.TimeoutExpired) as raised:
                    run_bash(["/bin/bash", "-c", "true"], cwd=".", env={}, timeout=5)
                self.assertIs(raised.exception, timeout)
                self.assertTrue(launch.call_args.kwargs["start_new_session"])
                self.assertEqual(launch.call_args.kwargs["stdin"], subprocess.DEVNULL)
                self.assertEqual(launch.call_args.args[0][1:3], ["--noprofile", "--norc"])
                stop.assert_called_once_with(child.pid, signal.SIGKILL)
