"""XTB's side of the remote-browser login (`/remote/*`): the member drives a Firefox through VNC.

The attempts, the display, the profile readers and the routes are shared
(picsou_sidecar.remote_browser). What is XTB's lives here: the page to open, the cookie
that tells a login is done, and the proof that the ticket in it works.

xStation is a single page: its address does not change once the member is signed in.
The ticket cookie does appear then, so it is the signal, and until it exists the shared
watcher is told there is no page yet.

Cookie values and tickets are never logged.
"""

from typing import Any
from urllib.parse import urlsplit

import httpx
from fastapi import APIRouter, HTTPException
from picsou_sidecar.remote_browser import attempts as shared
from picsou_sidecar.remote_browser import firefox_profile
from picsou_sidecar.remote_browser.routes import make_router

import session

START_URL = "https://xstation5.xtb.com/"
APP_HOST = "xstation5.xtb.com"
XTB_DOMAIN = "xtb.com"


def is_app_url(url: str | None) -> bool:
    if not url:
        return False
    parts = urlsplit(url)
    return parts.scheme == "https" and (parts.hostname or "").lower() == APP_HOST


def xtb_cookies(profile_dir: str) -> list[dict[str, Any]]:
    """The `*.xtb.com` cookies of the profile; the session store wins over the database."""
    stored = firefox_profile.read_session_store(profile_dir)
    return firefox_profile.merge_cookies(
        XTB_DOMAIN,
        firefox_profile.sqlite_cookies(profile_dir),
        firefox_profile.session_store_cookies(stored) if stored else [],
    )


class Attempts(shared.Attempts):
    def __init__(self) -> None:
        super().__init__(shared.Bank(
            log_name="xtb-auth",
            label="XTB",
            profiles_env="XTB_PROFILES_DIR",
            profiles_default="/data/profiles",
            socket_prefix="xtb-vnc-",
            start_url=lambda: START_URL,
            is_signed_in=is_app_url,
            cookies=xtb_cookies,
            complete=self._complete,
        ))
        # Tests replace it; None is the real network.
        self.transport: httpx.AsyncBaseTransport | None = None

    @staticmethod
    def _current_url(profile_dir: str, newer_than: float) -> str | None:
        """The open page, once this Firefox holds a ticket: before that the member is still typing."""
        stored = firefox_profile.read_session_store(profile_dir, newer_than)
        if not stored or session.ticket_from_cookies(xtb_cookies(profile_dir)) is None:
            return None
        return firefox_profile.selected_tab_url(stored)

    async def _complete(self, attempt: shared.Attempt, cookies: list[dict[str, Any]]) -> shared.Completion:
        """Done with the sessionState when XTB trades the ticket for a service ticket, else Retry."""
        ticket = session.ticket_from_cookies(cookies)
        if ticket is None:
            return shared.Retry()
        try:
            await session.service_ticket(ticket, self.transport)
        except HTTPException as exc:
            # A ticket left by an earlier login is refused until the member signs in again.
            self.log.info("XTB remote login ticket check failed status=%s", exc.status_code)
            return shared.Failed("UPSTREAM_FORMAT_CHANGED") if exc.status_code == 502 else shared.Retry()
        return shared.Done({"sessionState": session.serialize(ticket)})


attempts = Attempts()
router: APIRouter = make_router(attempts)
