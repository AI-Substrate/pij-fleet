"""Local test requests handled by the watcher's single sending process."""

import os
import socket
import stat

def open_control(path):
    try:
        info = path.lstat()
    except FileNotFoundError:
        pass
    else:
        if not stat.S_ISSOCK(info.st_mode) or info.st_uid != os.getuid():
            raise ValueError("unsafe control socket")
        path.unlink()
    server = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    try:
        server.bind(str(path))
        os.chmod(path, 0o600)
        server.listen(4)
        server.setblocking(False)
    except BaseException:
        server.close()
        raise
    return server


def submit_test(path):
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as client:
        client.settimeout(90)
        client.connect(str(path))
        client.sendall(b"test\n")
        response = client.recv(256).decode("ascii").strip()
    if response != "queued":
        raise ValueError(response or "watcher did not respond")
    return response


def handle_test(server, outbox, dry_run, now_ms):
    connection, _ = server.accept()
    with connection:
        connection.settimeout(0.1)
        try:
            if connection.recv(32) != b"test\n":
                response = "invalid request"
            elif dry_run:
                response = "test alerts are refused in dry-run"
            else:
                response = "queued" if outbox.enqueue_test(now_ms) else "test alert rate limited"
            connection.sendall((response + "\n").encode("ascii"))
        except Exception:
            return
