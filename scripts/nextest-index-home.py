"""Keep the real host's index slots out of agent and CLI tests."""

import os
import subprocess
import sys
import tempfile


# Nextest owns the process group and the test deadline. Keep the temporary home
# alive through the test, including any CLI children that inherit its environment.
with tempfile.TemporaryDirectory(prefix="codevetra-test-") as home:
    env = dict(os.environ, HOME=home, USERPROFILE=home)
    result = subprocess.run(sys.argv[1:], env=env, check=False)

sys.exit(result.returncode)
