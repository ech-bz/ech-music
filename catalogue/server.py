import json
import os
import re
from functools import partial
from http import HTTPStatus
from http.server import BaseHTTPRequestHandler, HTTPServer

import requests
from ytmusicapi import YTMusic
from ytmusicapi.exceptions import YTMusicError, YTMusicServerError


MAX_BODY_SIZE = 4096
RESULT_LIMIT = 25


class CatalogueServer(HTTPServer):
    def __init__(self, port):
        self.session = requests.Session()
        self.session.request = partial(self.session.request, timeout=(3, 5))
        self.catalogue = YTMusic(requests_session=self.session)
        super().__init__(("127.0.0.1", port), SearchHandler)

    def server_close(self):
        self.session.close()
        super().server_close()


class SearchHandler(BaseHTTPRequestHandler):
    timeout = 5

    def do_POST(self):
        if self.path != "/search":
            self.reply(HTTPStatus.NOT_FOUND, {"message": "Catalogue route not found."})
            return

        if self.headers.get_content_type() != "application/json":
            self.reply(HTTPStatus.UNSUPPORTED_MEDIA_TYPE, {"message": "Expected JSON."})
            return

        try:
            length = int(self.headers.get("Content-Length", 0))
            if not 0 < length <= MAX_BODY_SIZE:
                raise ValueError
            data = json.loads(self.rfile.read(length))
            query = data["query"]
            if not isinstance(query, str) or not query.strip() or len(query) > 200:
                raise ValueError
        except (KeyError, TypeError, ValueError):
            self.reply(HTTPStatus.BAD_REQUEST, {"message": "Invalid catalogue request."})
            return

        try:
            results = self.server.catalogue.search(
                query, filter="songs", limit=RESULT_LIMIT, ignore_spelling=True
            )
            recordings = [item for item in results if item.get("resultType") == "song"]
        except requests.Timeout:
            self.search_error(
                HTTPStatus.GATEWAY_TIMEOUT, "YouTube Music did not respond in time."
            )
        except requests.exceptions.InvalidHeader:
            self.search_error(
                HTTPStatus.BAD_GATEWAY,
                "ytmusicapi received an invalid YouTube Music visitor ID.",
            )
        except requests.RequestException as error:
            self.search_error(
                HTTPStatus.BAD_GATEWAY, f"YouTube Music network error ({type(error).__name__})."
            )
        except YTMusicServerError as error:
            upstream = re.match(r"Server returned HTTP (\d{3}):", str(error))
            if upstream:
                code = int(upstream[1])
                status = (
                    HTTPStatus.SERVICE_UNAVAILABLE if code in (429, 503) else HTTPStatus.BAD_GATEWAY
                )
                self.search_error(status, f"YouTube Music returned HTTP {code}.")
            else:
                self.search_error(HTTPStatus.BAD_GATEWAY, "YouTube Music rejected the search request.")
        except (AttributeError, IndexError, KeyError, TypeError, ValueError, YTMusicError) as error:
            self.search_error(
                HTTPStatus.BAD_GATEWAY,
                f"ytmusicapi could not read the YouTube Music response ({type(error).__name__}).",
            )
        else:
            self.reply(HTTPStatus.OK, recordings[:RESULT_LIMIT])

    def search_error(self, status, message):
        self.log_error("%s", message)
        self.reply(status, {"message": message})

    def reply(self, status, body):
        payload = json.dumps(body).encode("utf-8")
        try:
            self.send_response(status)
            self.send_header("Content-Type", "application/json; charset=utf-8")
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)
        except (ConnectionError, TimeoutError):
            pass


if __name__ == "__main__":
    port = int(os.environ.get("ECH_MUSIC_CATALOGUE_PORT", "8732"))
    with CatalogueServer(port) as server:
        print(f"ytmusicapi: http://127.0.0.1:{server.server_port}", flush=True)
        try:
            server.serve_forever()
        except KeyboardInterrupt:
            pass
