"""Read task-queue log records directly from a stopped store."""

import pathlib
import sqlite3
import struct


TOOLS = ['submit', 'lease', 'heartbeat', 'acknowledge', 'fail', 'list', 'stats']
PAYLOAD_AT = 5 + 1 + 8 + 8 + 4


def log_records(data):
    """The snapshot's sequence and each later log record as (sequence, tool, microseconds,
    arguments), where a tool is a name and arguments are the encoded values."""
    connection = sqlite3.connect(f'file:{pathlib.Path(data) / "service.sqlite"}?mode=ro',
                                 uri=True)
    try:
        snapshot = connection.execute('SELECT record FROM snapshot').fetchone()[0]
        rows = connection.execute('SELECT seq, record FROM log ORDER BY seq').fetchall()
    finally:
        connection.close()
    records = []
    for seq, record in rows:
        at = PAYLOAD_AT
        timer = record[at]
        index, arrival, count = struct.unpack('<IqI', record[at + 1:at + 17])
        at += 17 + 8  # the fields above, then the resulting state's checksum
        arguments = []
        for _ in range(count):
            (length,) = struct.unpack('<I', record[at:at + 4])
            arguments.append(record[at + 4:at + 4 + length])
            at += 4 + length
        records.append((seq, 'expire' if timer else TOOLS[index], arrival, arguments))
    return struct.unpack('<Q', snapshot[6:14])[0], records
