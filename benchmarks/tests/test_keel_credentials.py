"""Unit tests for benchmarks/keel_credentials.py."""

from __future__ import annotations

import io
import json
import os
import sys
import tempfile
import unittest
import urllib.error
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

from benchmarks import keel_credentials  # noqa: E402


class _FakeHttpResponse:
    def __init__(self, body: str, status: int = 200) -> None:
        self._body = body.encode("utf-8")
        self.status = status

    def read(self) -> bytes:
        return self._body

    def __enter__(self) -> _FakeHttpResponse:
        return self

    def __exit__(self, *_: object) -> None:
        return None


class KeelCredentialsTests(unittest.TestCase):
    def test_default_credentials_path_respects_override_and_platforms(self) -> None:
        self.assertEqual(
            keel_credentials.default_credentials_path(
                {"KEEL_CREDENTIALS": "/custom/creds.json"}
            ),
            Path("/custom/creds.json"),
        )
        self.assertEqual(
            keel_credentials.default_credentials_path(
                {"HOME": "/Users/alice"}, platform="darwin", os_name="posix"
            ),
            Path("/Users/alice/Library/Application Support/keel/credentials.json"),
        )
        self.assertEqual(
            keel_credentials.default_credentials_path(
                {"XDG_CONFIG_HOME": "/xdg", "HOME": "/home/alice"},
                platform="linux",
                os_name="posix",
            ),
            Path("/xdg/keel/credentials.json"),
        )
        self.assertEqual(
            keel_credentials.default_credentials_path(
                {"HOME": "/home/alice"}, platform="linux", os_name="posix"
            ),
            Path("/home/alice/.config/keel/credentials.json"),
        )
        self.assertEqual(
            keel_credentials.default_credentials_path(
                {"APPDATA": "C:/Users/alice/AppData/Roaming"},
                platform="win32",
                os_name="nt",
            ),
            Path("C:/Users/alice/AppData/Roaming/keel/credentials.json"),
        )
        self.assertIsNone(
            keel_credentials.default_credentials_path({}, platform="linux", os_name="posix")
        )

    def test_resolves_plain_secret_and_unexpired_oauth_token(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            path = Path(temporary) / "credentials.json"
            path.write_text(
                json.dumps(
                    {
                        "version": 1,
                        "credentials": {
                            "openai": "sk-plain",
                            "grok": {
                                "access_token": "grok-oauth-live",
                                "refresh_token": "grok-refresh",
                                "expires_at": 2000,
                                "token_type": "Bearer",
                                "client_id": "client-1",
                                "token_url": "https://auth.x.ai/oauth2/token",
                            },
                        },
                    }
                ),
                encoding="utf-8",
            )
            env = {"KEEL_CREDENTIALS": str(path)}
            self.assertEqual(
                keel_credentials.resolve_stored_credential("openai", environ=env),
                "sk-plain",
            )
            self.assertEqual(
                keel_credentials.resolve_stored_credential(
                    "grok", environ=env, now_fn=lambda: 1000.0
                ),
                "grok-oauth-live",
            )
            self.assertIsNone(
                keel_credentials.resolve_stored_credential("missing", environ=env)
            )

    def test_refreshes_expired_oauth_token_and_persists_atomically(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            path = Path(temporary) / "credentials.json"
            path.write_text(
                json.dumps(
                    {
                        "version": 1,
                        "credentials": {
                            "other": "keep-me",
                            "grok": {
                                "access_token": "old-access",
                                "refresh_token": "old-refresh",
                                "expires_at": 1000,
                                "token_type": "Bearer",
                                "client_id": "client-1",
                                "token_url": "https://auth.x.ai/oauth2/token",
                            },
                        },
                    }
                ),
                encoding="utf-8",
            )
            captured: dict[str, object] = {}

            def fake_http_open(request, timeout=None):
                captured["url"] = request.full_url
                captured["body"] = request.data.decode("utf-8")
                captured["timeout"] = timeout
                return _FakeHttpResponse(
                    json.dumps(
                        {
                            "access_token": "new-access",
                            "refresh_token": "new-refresh",
                            "expires_in": 3600,
                            "token_type": "Bearer",
                        }
                    )
                )

            token = keel_credentials.resolve_stored_credential(
                "grok",
                environ={"KEEL_CREDENTIALS": str(path)},
                now_fn=lambda: 980.0,  # within 60s skew
                http_open=fake_http_open,
            )
            self.assertEqual(token, "new-access")
            self.assertEqual(captured["url"], "https://auth.x.ai/oauth2/token")
            self.assertIn("grant_type=refresh_token", str(captured["body"]))
            self.assertIn("refresh_token=old-refresh", str(captured["body"]))
            self.assertIn("client_id=client-1", str(captured["body"]))

            saved = json.loads(path.read_text(encoding="utf-8"))
            self.assertEqual(saved["credentials"]["other"], "keep-me")
            self.assertEqual(saved["credentials"]["grok"]["access_token"], "new-access")
            self.assertEqual(saved["credentials"]["grok"]["refresh_token"], "new-refresh")
            self.assertEqual(saved["credentials"]["grok"]["expires_at"], 980 + 3600)
            if os.name != "nt":
                self.assertEqual(path.stat().st_mode & 0o777, 0o600)

    def test_refresh_failure_raises_without_leaking_secrets(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            path = Path(temporary) / "credentials.json"
            path.write_text(
                json.dumps(
                    {
                        "version": 1,
                        "credentials": {
                            "grok": {
                                "access_token": "secret-old-access",
                                "refresh_token": "secret-old-refresh",
                                "expires_at": 100,
                                "client_id": "client-1",
                                "token_url": "https://auth.x.ai/oauth2/token",
                            }
                        },
                    }
                ),
                encoding="utf-8",
            )

            def failing_http_open(request, timeout=None):
                raise urllib.error.HTTPError(
                    request.full_url,
                    400,
                    "Bad Request",
                    {},
                    io.BytesIO(
                        json.dumps(
                            {
                                "error": "invalid_grant",
                                "error_description": "refresh token revoked",
                            }
                        ).encode("utf-8")
                    ),
                )

            with self.assertRaises(keel_credentials.CredentialStoreError) as caught:
                keel_credentials.resolve_stored_credential(
                    "grok",
                    environ={"KEEL_CREDENTIALS": str(path)},
                    now_fn=lambda: 500.0,
                    http_open=failing_http_open,
                )
            message = str(caught.exception)
            self.assertIn("invalid_grant", message)
            self.assertNotIn("secret-old-access", message)
            self.assertNotIn("secret-old-refresh", message)

    def test_rejects_symlink_credential_store(self) -> None:
        if os.name == "nt":
            self.skipTest("symlink privileges vary on Windows")
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            target = root / "real.json"
            target.write_text(
                json.dumps({"version": 1, "credentials": {"grok": "tok"}}),
                encoding="utf-8",
            )
            link = root / "credentials.json"
            link.symlink_to(target)
            with self.assertRaisesRegex(
                keel_credentials.CredentialStoreError, "symbolic link"
            ):
                keel_credentials.resolve_stored_credential(
                    "grok", environ={"KEEL_CREDENTIALS": str(link)}
                )


if __name__ == "__main__":
    unittest.main()
