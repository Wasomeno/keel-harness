"""Host-side reader and OAuth refresher for keel's persistent credential store.

Benchmark containers run in isolated filesystems (and often behind a
single-origin network relay that cannot reach OAuth token endpoints such as
``https://auth.x.ai``).  Resolving and refreshing stored credentials on the
host keeps long-lived refresh tokens out of the container and lets container
runs receive a fresh bearer token via standard environment variables.

The file format and resolution rules match
``crates/keel-llm-route/src/credentials.rs`` and ``oauth.rs``.
"""

from __future__ import annotations

import json
import os
import ssl
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from collections.abc import Callable, Mapping
from pathlib import Path
from typing import Any

CREDENTIALS_ENV = "KEEL_CREDENTIALS"
CREDENTIALS_VERSION = 1
OAUTH_EXPIRY_SKEW_SECS = 60
_REFRESH_TIMEOUT_SECS = 30
_MAX_ERROR_CHARS = 300

_REFRESH_LOCK = threading.Lock()


class CredentialStoreError(Exception):
    """Raised when the credential store is unreadable or OAuth refresh fails.

    Messages never include secret values (API keys, access tokens, or refresh
    tokens).
    """


def default_credentials_path(
    environ: Mapping[str, str] | None = None,
    *,
    platform: str | None = None,
    os_name: str | None = None,
) -> Path | None:
    """Return ``KEEL_CREDENTIALS`` or the platform default credential store path."""
    env = os.environ if environ is None else environ
    override = env.get(CREDENTIALS_ENV)
    if override:
        return Path(override)

    plat = sys.platform if platform is None else platform
    name = os.name if os_name is None else os_name

    if plat == "darwin":
        home = env.get("HOME")
        if not home:
            return None
        return Path(home) / "Library" / "Application Support" / "keel" / "credentials.json"

    if name == "nt":
        appdata = env.get("APPDATA")
        if not appdata:
            return None
        return Path(appdata) / "keel" / "credentials.json"

    xdg = env.get("XDG_CONFIG_HOME")
    if xdg:
        return Path(xdg) / "keel" / "credentials.json"
    home = env.get("HOME")
    if not home:
        return None
    return Path(home) / ".config" / "keel" / "credentials.json"


def _read_store_data(path: Path) -> dict[str, Any]:
    if path.is_symlink():
        raise CredentialStoreError(f"{path}: the credential store must not be a symbolic link")
    if not path.exists():
        raise FileNotFoundError(path)
    if not path.is_file():
        raise CredentialStoreError(f"{path}: the credential path is not a regular file")

    try:
        raw = path.read_text(encoding="utf-8")
    except OSError as exc:
        raise CredentialStoreError(f"{path}: {exc}") from exc

    try:
        data = json.loads(raw)
    except json.JSONDecodeError as exc:
        raise CredentialStoreError(
            f"{path}: the credential file is not valid JSON (line {exc.lineno}, column {exc.colno})"
        ) from exc

    if not isinstance(data, dict):
        raise CredentialStoreError(f"{path}: the credential file has an unreadable shape")
    version = data.get("version")
    if version != CREDENTIALS_VERSION:
        raise CredentialStoreError(
            f"{path}: credential file version {version!r} is not supported; expected {CREDENTIALS_VERSION}"
        )
    credentials = data.get("credentials")
    if credentials is None:
        data["credentials"] = {}
    elif not isinstance(credentials, dict):
        raise CredentialStoreError(f"{path}: the credential file has an unreadable shape")
    return data


def _write_store_data(path: Path, data: Mapping[str, Any]) -> None:
    if path.is_symlink():
        raise CredentialStoreError(f"{path}: the credential store must not be a symbolic link")
    encoded = json.dumps(data, indent=2) + "\n"
    parent = path.parent
    parent.mkdir(parents=True, exist_ok=True)
    fd, tmp_name = tempfile.mkstemp(prefix=f".{path.name}.", suffix=".tmp", dir=str(parent))
    tmp_path = Path(tmp_name)
    try:
        if os.name != "nt":
            os.fchmod(fd, 0o600)
        with os.fdopen(fd, "w", encoding="utf-8") as handle:
            handle.write(encoded)
            handle.flush()
            os.fsync(handle.fileno())
        os.replace(tmp_path, path)
    except OSError as exc:
        try:
            tmp_path.unlink(missing_ok=True)
        except OSError:
            pass
        raise CredentialStoreError(f"{path}: could not persist refreshed OAuth tokens: {exc}") from exc


def _oauth_is_expired(
    entry: Mapping[str, Any], now_epoch_secs: float, skew_secs: int
) -> bool:
    access_token = entry.get("access_token")
    if not isinstance(access_token, str) or not access_token.strip():
        return True
    expires_at = entry.get("expires_at")
    if expires_at is None:
        return False
    if isinstance(expires_at, bool) or not isinstance(expires_at, (int, float)):
        return False
    return now_epoch_secs + skew_secs >= float(expires_at)


def _sanitize_error_text(text: str) -> str:
    collapsed = " ".join(text.split())
    if len(collapsed) > _MAX_ERROR_CHARS:
        return collapsed[:_MAX_ERROR_CHARS] + "..."
    return collapsed


def _parse_oauth_error_message(status: int, body: str) -> str:
    try:
        parsed = json.loads(body)
    except json.JSONDecodeError:
        parsed = None
    if isinstance(parsed, dict):
        err = parsed.get("error")
        desc = parsed.get("error_description")
        parts = [str(part).strip() for part in (err, desc) if isinstance(part, str) and part.strip()]
        if parts:
            return f"OAuth token endpoint returned HTTP {status}: {_sanitize_error_text(' - '.join(parts))}"
    return f"OAuth token endpoint returned HTTP {status}"


def _default_urlopen(request: urllib.request.Request, timeout: int = _REFRESH_TIMEOUT_SECS) -> Any:
    ctx = ssl.create_default_context()
    if ctx.cert_store_stats().get("x509_ca", 0) == 0:
        cafile = next(
            (
                path
                for path in ("/etc/ssl/cert.pem", "/etc/ssl/certs/ca-certificates.crt")
                if os.path.isfile(path)
            ),
            None,
        )
        if cafile is None:
            try:
                import certifi  # type: ignore[import-not-found]

                cafile = certifi.where()
            except ImportError:
                cafile = None
        if cafile is not None:
            ctx.load_verify_locations(cafile=cafile)
            return urllib.request.urlopen(request, timeout=timeout, context=ctx)
    return urllib.request.urlopen(request, timeout=timeout)


def _refresh_oauth_token(
    key: str,
    entry: Mapping[str, Any],
    *,
    now_epoch_secs: float,
    http_open: Callable[..., Any] | None = None,
) -> dict[str, Any]:
    refresh_token = entry.get("refresh_token")
    token_url = entry.get("token_url")
    client_id = entry.get("client_id")
    if (
        not isinstance(refresh_token, str)
        or not refresh_token.strip()
        or not isinstance(token_url, str)
        or not token_url.strip()
        or not isinstance(client_id, str)
        or not client_id.strip()
    ):
        raise CredentialStoreError(
            f"credential `{key}` OAuth error: access token expired and no refresh "
            f"metadata is stored; re-run `keel auth login {key}`"
        )

    parsed_url = urllib.parse.urlsplit(token_url)
    if parsed_url.scheme not in ("http", "https") or not parsed_url.netloc:
        raise CredentialStoreError(
            f"credential `{key}` OAuth error: invalid token_url scheme"
        )

    payload = urllib.parse.urlencode(
        {
            "grant_type": "refresh_token",
            "refresh_token": refresh_token,
            "client_id": client_id,
        }
    ).encode("utf-8")
    request = urllib.request.Request(
        token_url,
        data=payload,
        headers={"Content-Type": "application/x-www-form-urlencoded"},
        method="POST",
    )

    opener = _default_urlopen if http_open is None else http_open
    try:
        with opener(request, timeout=_REFRESH_TIMEOUT_SECS) as response:
            status = getattr(response, "status", 200)
            raw_body = response.read().decode("utf-8", errors="replace")
    except urllib.error.HTTPError as exc:
        err_body = ""
        try:
            err_body = exc.read().decode("utf-8", errors="replace")
        except Exception:
            pass
        raise CredentialStoreError(
            f"credential `{key}` OAuth error: {_parse_oauth_error_message(exc.code, err_body)}"
        ) from None
    except urllib.error.URLError as exc:
        raise CredentialStoreError(
            f"credential `{key}` OAuth error: token refresh request failed ({exc.reason})"
        ) from None
    except Exception as exc:
        raise CredentialStoreError(
            f"credential `{key}` OAuth error: token refresh failed ({type(exc).__name__})"
        ) from None

    if status < 200 or status >= 300:
        raise CredentialStoreError(
            f"credential `{key}` OAuth error: {_parse_oauth_error_message(status, raw_body)}"
        )

    try:
        token_data = json.loads(raw_body)
    except json.JSONDecodeError as exc:
        raise CredentialStoreError(
            f"credential `{key}` OAuth error: invalid JSON from token endpoint ({exc.msg})"
        ) from None

    if not isinstance(token_data, dict):
        raise CredentialStoreError(
            f"credential `{key}` OAuth error: unexpected token response shape"
        )

    access_token = token_data.get("access_token")
    if not isinstance(access_token, str) or not access_token.strip():
        raise CredentialStoreError(
            f"credential `{key}` OAuth error: token response missing access_token"
        )

    new_refresh = token_data.get("refresh_token")
    if not isinstance(new_refresh, str) or not new_refresh.strip():
        new_refresh = refresh_token

    token_type = token_data.get("token_type")
    if not isinstance(token_type, str) or not token_type.strip():
        existing_type = entry.get("token_type")
        token_type = existing_type if isinstance(existing_type, str) and existing_type.strip() else "Bearer"

    updated: dict[str, Any] = {
        "access_token": access_token,
        "refresh_token": new_refresh,
        "token_type": token_type,
        "client_id": client_id,
        "token_url": token_url,
    }
    expires_in = token_data.get("expires_in")
    if isinstance(expires_in, (int, float)) and not isinstance(expires_in, bool) and expires_in > 0:
        updated["expires_at"] = int(now_epoch_secs) + int(expires_in)

    return updated


def resolve_stored_credential(
    key: str,
    *,
    environ: Mapping[str, str] | None = None,
    skew_secs: int = OAUTH_EXPIRY_SKEW_SECS,
    refresh: bool = True,
    http_open: Callable[..., Any] | None = None,
    now_fn: Callable[[], float] | None = None,
) -> str | None:
    """Resolve ``key`` from the host's keel credential store.

    Returns ``None`` when no store file exists or ``key`` is absent.  Plain
    secrets are returned directly.  OAuth token sets are checked for expiry;
    when ``refresh=True`` and an access token is expired or within
    ``skew_secs`` of expiry, it is refreshed via ``refresh_token`` and
    persisted back to the store before returning the new ``access_token``.
    """
    clock = time.time if now_fn is None else now_fn
    path = default_credentials_path(environ)
    if path is None:
        return None

    try:
        data = _read_store_data(path)
    except FileNotFoundError:
        return None

    credentials = data["credentials"]
    entry = credentials.get(key)
    if entry is None:
        return None

    if isinstance(entry, str):
        return entry if entry.strip() else None

    if not isinstance(entry, dict):
        raise CredentialStoreError(f"{path}: credential `{key}` has an unreadable shape")

    now = float(clock())
    if not _oauth_is_expired(entry, now, skew_secs):
        return str(entry["access_token"])

    if not refresh:
        raise CredentialStoreError(
            f"credential `{key}` OAuth error: stored access token is expired; "
            f"refresh or re-run `keel auth login {key}`"
        )

    with _REFRESH_LOCK:
        # Re-read under lock so concurrent callers share one refresh.
        data = _read_store_data(path)
        credentials = data["credentials"]
        entry = credentials.get(key)
        if isinstance(entry, str):
            return entry if entry.strip() else None
        if not isinstance(entry, dict):
            return None
        now = float(clock())
        if not _oauth_is_expired(entry, now, skew_secs):
            return str(entry["access_token"])

        refreshed = _refresh_oauth_token(
            key,
            entry,
            now_epoch_secs=now,
            http_open=http_open,
        )
        credentials[key] = refreshed
        _write_store_data(path, data)
        return str(refreshed["access_token"])
