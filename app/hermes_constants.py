"""Path adapter for the vendored upstream Hermes control-lease module."""
from pathlib import Path

import config


def get_hermes_home():
    return config.STATE_DIR


def hermes_home_key(path=None):
    return str(Path(path or get_hermes_home()).resolve())


def secure_parent_dir(path):
    Path(path).parent.mkdir(parents=True, exist_ok=True)
    Path(path).parent.chmod(0o700)
