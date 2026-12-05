"""``python -m human_interface`` starts the site."""

from __future__ import annotations

import logging

import uvicorn

from .app import create_app
from .config import Settings, insecure_cookie_warning


def main() -> None:
    settings = Settings()
    warning = insecure_cookie_warning(settings)
    if warning:
        logging.getLogger("human_interface").warning(warning)
    uvicorn.run(
        create_app(settings), host=settings.host, port=settings.port, log_level="info", access_log=False
    )


if __name__ == "__main__":
    main()
