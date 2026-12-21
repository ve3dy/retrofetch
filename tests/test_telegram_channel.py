from __future__ import annotations

from typing import Any

import pytest
from curl_cffi.requests import Response

from retrofetch.sources import SourceUnavailable
from retrofetch.sources.telegram_channel import TelegramChannelSource

FEED = "https://t.me/s/GAMESNintendoSWITCH"


def _message(post_id: int, body: str) -> str:
    return (
        f'<div class="tgme_widget_message" data-post="GAMESNintendoSWITCH/{post_id}">'
        f'<div class="tgme_widget_message_text js-message_text" dir="auto">{body}</div>'
        "</div>"
    )


def _feed(*messages: str) -> str:
    return "<html><body>" + "".join(messages) + "</body></html>"


def _response(
    url: str,
    body: str = "",
    status: int = 200,
    headers: dict[str, str] | None = None,
) -> Response:
    response = Response()
    response.url = url
    response.status_code = status
    response.headers.update({"Content-Type": "text/html", **(headers or {})})
    response.content = body.encode()
    return response


class FixtureTelegram(TelegramChannelSource):
    def __init__(self, pages: dict[str, str | Response], shortname: str = "switch"):
        super().__init__({"shortname": shortname})
        self.pages = pages
        self.calls: list[tuple[str, str, dict[str, Any]]] = []

    def _get(self, url: str) -> str:
        self.calls.append(("GET", url, {}))
        page = self.pages[url]
        assert isinstance(page, str)
        return page

    def _request(self, method: str, url: str, **kwargs: Any) -> Response:
        self.calls.append((method, url, kwargs))
        page = self.pages[url]
        assert isinstance(page, Response)
        return page


def test_feed_pagination_filters_unsupported_hosts_and_orders_newest_first() -> None:
    first = _feed(
        _message(
            101,
            'Teste Eden Android v0.2.1 <a href="https://youtu.be/x">https://youtu.be/x</a>'
            "<br><br>Media Game<br><br><i><b>📥</b></i>  Link<br><br>"
            'Download <a href="https://www.mediafire.com/file/abc123/Media_Game.nsp/file">link</a>'
            '<br>Update 1.0 <a href="https://gofile.io/d/update">update</a>',
        )
        + _message(
            100,
            "Mega Game<br><br>📥  Link<br><br>"
            'Download <a href="https://megaup.net/key/Mega-Game.rar">link</a>',
        ),
    )
    second = _feed(
        _message(
            99,
            "Buzz Game<br><br>📥  Link<br><br>"
            'Download <a href="https://buzzheavier.com/bz99">link</a>',
        )
    )
    source = FixtureTelegram(
        {
            FEED: first,
            FEED + "?before=100": second,
            FEED + "?before=99": _feed(),
        }
    )

    assert source.list_popular(10) == ["Media Game", "Buzz Game"]
    assert [url for _, url, _ in source.calls] == [
        FEED,
        FEED + "?before=100",
        FEED + "?before=99",
    ]
    assert source.find_url_for_game("Missing") is None


def test_mediafire_and_buzzheavier_resolve_without_payload_fetch() -> None:
    media_page = "https://www.mediafire.com/file/abc123/Media_Game.nsp/file"
    media_direct = "https://download1650.mediafire.com/token/Media_Game.nsp"
    buzz_page = "https://buzzheavier.com/bz99"
    buzz_endpoint = buzz_page + "/download?t=fixture"
    buzz_direct = "https://ts.buzzheavier.com/d/bz99?v=fixture"
    feed = _feed(
        _message(
            102,
            "Media Game<br><br>📥  Link<br><br>"
            f'Download <a href="{media_page}">link</a>',
        )
        + _message(
            101,
            "Buzz Game<br><br>📥  Link<br><br>"
            f'Download <a href="{buzz_page}">link</a>',
        )
    )
    source = FixtureTelegram(
        {
            FEED: feed,
            media_page: (
                f'<a href="{media_direct}">Download</a>'
            ),
            media_direct: _response(
                media_direct,
                headers={
                    "Content-Disposition": 'attachment; filename="Media_Game.nsp"',
                    "Content-Length": "4096",
                },
            ),
            buzz_page: (
                "<title>Buzz_Game_SWITCH_NSP_BASE_GAME.rar</title>"
                '<a class="download-btn" hx-get="/bz99/download?t=fixture">Get</a>'
            ),
            buzz_endpoint: _response(
                buzz_endpoint, status=204, headers={"HX-Redirect": buzz_direct}
            ),
        }
    )

    media = source.find_url_for_game("Media Game")
    assert media is not None
    assert (media.url, media.filename, media.expected_size) == (
        media_direct,
        "Media_Game.nsp",
        4096,
    )
    buzz = source.find_url_for_game("Buzz Game")
    assert buzz is not None
    assert (buzz.url, buzz.filename) == (
        buzz_direct,
        "Buzz_Game_SWITCH_NSP_BASE_GAME.rar",
    )
    assert ("HEAD", media_direct, {}) in source.calls
    assert ("GET", buzz_endpoint, {
        "headers": {
            "HX-Request": "true",
            "HX-Current-URL": buzz_page,
            "Referer": buzz_page,
        },
        "follow_redirects": False,
    }) in source.calls


def test_inline_anchor_markup_preserves_game_title() -> None:
    page = (
        "https://www.mediafire.com/file/fp1/Freedom_Planet0100EB800B614000v0_Switch-xci.com.nsp/file"
    )
    feed = _feed(
        _message(
            1,
            'Freedom Planet<br><br><i><b>📥</b></i>  Link<br><br>'
            f'Download <a href="{page}">https://www.mediafire.com/file/fp1/'
            "Freedom_Planet<i>0100EB800B614000</i>v0_Switch-xci.com.nsp/file</a>",
        )
    )
    source = FixtureTelegram({FEED: feed})
    assert source.list_popular(1) == ["Freedom Planet"]


def test_mediafire_ambiguous_links_and_unsupported_hosts_fail_closed() -> None:
    page = "https://www.mediafire.com/file/key123/Game.nsp/file"
    feed = _feed(
        _message(
            1,
            f"Game<br><br>Download <a href=\"{page}\">link</a>",
        )
        + _message(
            2,
            'Other<br><br>Download <a href="https://send.now/abc">link</a>',
        )
    )
    source = FixtureTelegram(
        {
            FEED: feed,
            page: (
                '<a href="https://download1.mediafire.com/a/Game.nsp">a</a>'
                '<a href="https://download2.mediafire.com/b/Game.nsp">b</a>'
            ),
        }
    )
    assert source.list_popular(1) == ["Game"]
    with pytest.raises(SourceUnavailable, match="one direct download"):
        source.find_url_for_game("Game")


def test_buzzheavier_title_matching_keeps_publisher_prefix_words() -> None:
    buzz = "https://buzzheavier.com/ufc456"
    endpoint = buzz + "/download?t=fixture"
    direct = "https://ts.buzzheavier.com/d/ufc456?v=fixture"
    feed = _feed(
        _message(
            7,
            "EA Sports UFC 5<br><br>📥  Link<br><br>"
            f'Download <a href="{buzz}">link</a>',
        )
    )
    source = FixtureTelegram(
        {
            FEED: feed,
            buzz: (
                "<title>UFC 5 PS5 PPSA03541.7z</title>"
                '<a class="download-btn" hx-get="/ufc456/download?t=fixture">Get</a>'
            ),
            endpoint: _response(endpoint, status=204, headers={"HX-Redirect": direct}),
        }
    )
    candidate = source.find_url_for_game("EA Sports UFC 5")
    assert candidate is not None
    assert candidate.filename == "UFC 5 PS5 PPSA03541.7z"


def test_shared_cache_avoids_refetching_feed_across_instances() -> None:
    media_page = "https://www.mediafire.com/file/abc123/Media_Game.nsp/file"
    media_direct = "https://download1650.mediafire.com/token/Media_Game.nsp"
    feed = _feed(
        _message(
            102,
            "Media Game<br><br>📥  Link<br><br>"
            f'Download <a href="{media_page}">link</a>',
        )
    )
    pages: dict[str, str | Response] = {
        FEED: feed,
        media_page: f'<a href="{media_direct}">Download</a>',
        media_direct: _response(
            media_direct,
            headers={
                "Content-Disposition": 'attachment; filename="Media_Game.nsp"',
                "Content-Length": "4096",
            },
        ),
    }
    shared: dict[Any, Any] = {}
    first = FixtureTelegram(pages)
    second = FixtureTelegram(pages)
    first.bind_shared_cache(shared)
    second.bind_shared_cache(shared)

    assert first.list_popular(1) == ["Media Game"]
    candidate = second.find_url_for_game("Media Game")
    assert candidate is not None
    assert candidate.filename == "Media_Game.nsp"
    assert [url for _, url, _ in first.calls] == [FEED]
    assert [url for _, url, _ in second.calls] == [media_page, media_direct]
