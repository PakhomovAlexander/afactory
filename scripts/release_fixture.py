"""Permission scope for disposable release test checkouts and their children."""
from contextlib import contextmanager
import os


@contextmanager
def fixture_umask():
    """Mask group and other writes while preserving stricter caller permissions."""
    previous = os.umask(0o777)
    try:
        os.umask(previous | 0o022)
        yield
    finally:
        os.umask(previous)
