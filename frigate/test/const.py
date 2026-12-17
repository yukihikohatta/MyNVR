"""Constants for testing."""

import gc
import os

TEST_DB = "test.db"
TEST_DB_CLEANUPS = ["test.db", "test.db-shm", "test.db-wal"]


def remove_test_db(db=None) -> None:
    """Close the test database and delete its files.

    Windows cannot delete a database file while any connection to it is open,
    which would leave the next test with this test's rows.
    """
    if db is not None:
        stop = getattr(db, "stop", None)

        # the writer thread of a SqliteQueueDatabase has its own connection
        if stop is not None:
            stop()

        if not db.is_closed():
            db.close()

    # connections of threads that have ended close when collected
    gc.collect()

    for file in TEST_DB_CLEANUPS:
        try:
            os.remove(file)
        except FileNotFoundError:
            pass
