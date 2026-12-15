"""Calls to Plow from the box. The VM's proxy at PLOW_API_BASE adds the agent's credential, so none is on the box."""
import json
import os
import urllib.error
import urllib.request


def call(path, method, body):
    """Plow's open answer to a JSON `body`, or none. A 4xx or 5xx raises urllib.error.HTTPError, an OSError."""
    return urllib.request.urlopen(urllib.request.Request(
        os.environ["PLOW_API_BASE"].rstrip("/") + path, method=method,
        data=None if body is None else json.dumps(body).encode(),
        headers={"Authorization": "Bearer proxied", "Accept": "application/json", "Content-Type": "application/json"}),
        timeout=30)


def status_of(path, method, body):
    """Plow's HTTP status for a call, its answer unread; an OSError when it can't reach Plow."""
    try:
        with call(path, method, body) as r:
            return r.status
    except urllib.error.HTTPError as e:
        return e.code
