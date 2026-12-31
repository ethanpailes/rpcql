"""Minimal car dealership web app using Python stdlib HTTPServer and pymysql."""

from __future__ import annotations

from html import escape
from http import HTTPStatus
from http.server import BaseHTTPRequestHandler, HTTPServer
import os
from pathlib import Path
import sys
from typing import Any
from urllib.parse import parse_qs, unquote, urlsplit
import uuid

from rpcql.inventory import (
    InventoryClient,
    InventoryFilter,
    InventorySort,
    NewMake,
    PatchKeep,
    PatchSet,
    VehiclePatch,
)
from rpcql.sales import LeaderboardSort, SalesClient
from rpcql.showroom import ShowroomClient

BASE_DIR = Path(__file__).resolve().parent
FUELS = ("gasoline", "hybrid", "electric", "diesel")

PAGE_STYLE = (
    "body { font-family: system-ui, sans-serif; max-width: 960px; margin: 1.5rem auto; "
    "padding: 0 1rem; line-height: 1.4; }"
    "nav { margin-bottom: 1.5rem; border-bottom: 1px solid #ccc; padding-bottom: 0.5rem; }"
    "nav a { margin-right: 1rem; }"
    "table { border-collapse: collapse; width: 100%; margin: 1rem 0; }"
    "th, td { border: 1px solid #ddd; padding: 0.4rem 0.6rem; text-align: left; }"
    "form.inline > * { margin-right: 0.5rem; margin-bottom: 0.5rem; }"
    "fieldset { margin: 1rem 0; }"
    "label { display: inline-block; margin-right: 0.75rem; margin-bottom: 0.4rem; }"
)


def format_dollars(cents: int) -> str:
    return f"${cents // 100}.{abs(cents) % 100:02d}"


def format_optional_dollars(cents: int | None) -> str:
    return format_dollars(cents) if cents is not None else "$0.00"


def render_page(title: str, body: str) -> str:
    return (
        "<!doctype html><html><head><meta charset=\"utf-8\">"
        f"<title>{escape(title)} — Car Dealership</title>"
        f"<style>{PAGE_STYLE}</style></head><body>"
        "<nav><a href=\"/\">Inventory</a><a href=\"/staff\">Staff Dashboard</a></nav>"
        f"{body}</body></html>"
    )


def first_param(params: dict[str, list[str]], key: str) -> str:
    values = params.get(key)
    return values[0] if values else ""


def parse_optional_int(raw: str) -> int | None:
    stripped = raw.strip()
    if not stripped:
        return None
    try:
        return int(stripped)
    except ValueError:
        return None


def make_handler(conn: Any) -> type[BaseHTTPRequestHandler]:
    class DealershipHandler(BaseHTTPRequestHandler):
        def do_GET(self) -> None:
            parsed = urlsplit(self.path)
            path = parsed.path
            query = parse_qs(parsed.query, keep_blank_values=True)
            try:
                if path == "/":
                    self._handle_index(query)
                elif path == "/staff":
                    self._handle_staff(query)
                elif path.startswith("/vehicles/"):
                    vehicle_id = unquote(path.removeprefix("/vehicles/"))
                    if "/" in vehicle_id or not vehicle_id:
                        self._send_text(HTTPStatus.NOT_FOUND, "not found")
                        return
                    self._handle_vehicle(vehicle_id)
                else:
                    self._send_text(HTTPStatus.NOT_FOUND, "not found")
            except Exception as exc:
                self._send_text(HTTPStatus.INTERNAL_SERVER_ERROR, str(exc))

        def do_POST(self) -> None:
            parsed = urlsplit(self.path)
            path = parsed.path
            form = self._read_form()
            try:
                parts = [unquote(part) for part in path.strip("/").split("/") if part]
                if len(parts) == 3 and parts[0] == "vehicles":
                    vehicle_id, action = parts[1], parts[2]
                    if action == "patch":
                        self._handle_patch(vehicle_id, form)
                        return
                    if action == "test-drives":
                        self._handle_book_test_drive(vehicle_id, form)
                        return
                    if action == "sell":
                        self._handle_sell(vehicle_id, form)
                        return
                if (
                    len(parts) == 3
                    and parts[0] == "test-drives"
                    and parts[2] == "delete"
                ):
                    self._handle_delete_test_drive(parts[1])
                    return
                if len(parts) == 2 and parts[0] == "makes" and parts[1] == "import":
                    self._handle_import_makes(form)
                    return
                self._send_text(HTTPStatus.NOT_FOUND, "not found")
            except Exception as exc:
                self._send_text(HTTPStatus.INTERNAL_SERVER_ERROR, str(exc))

        def _handle_index(self, query: dict[str, list[str]]) -> None:
            selected_make = first_param(query, "make")
            selected_style = first_param(query, "body_style")
            selected_fuel = first_param(query, "fuel")
            max_price_str = first_param(query, "max_price")
            selected_location = first_param(query, "location_id")
            sort_key = first_param(query, "sort")

            sort_map = {
                "price_asc": InventorySort.PRICE_ASC,
                "price_desc": InventorySort.PRICE_DESC,
                "year_desc": InventorySort.YEAR_DESC,
                "mileage_asc": InventorySort.MILEAGE_ASC,
            }
            sort_order = sort_map.get(sort_key, InventorySort.FEATURED_FIRST)
            if sort_key not in sort_map:
                sort_key = "featured"

            max_price_dollars = parse_optional_int(max_price_str)
            inventory_filter = InventoryFilter(
                makes=[selected_make] if selected_make else [],
                body_styles=[selected_style] if selected_style else [],
                conditions=[],
                fuel_types=[selected_fuel] if selected_fuel else [],
                location_id=parse_optional_int(selected_location),
                min_year=None,
                max_year=None,
                min_price_cents=None,
                max_price_cents=(
                    max_price_dollars * 100 if max_price_dollars is not None else None
                ),
                max_mileage=None,
                include_unavailable=False,
                sort=sort_order,
                limit=None,
                offset=0,
            )

            inventory_client = InventoryClient(conn)
            vehicles = inventory_client.search_inventory(inventory_filter)
            makes = inventory_client.counts_by_make(None)
            styles = inventory_client.counts_by_body_style()
            locations = ShowroomClient(conn).list_locations()

            make_options = "".join(
                f"<option value=\"{escape(item.make, quote=True)}\""
                f"{' selected' if item.make == selected_make else ''}>"
                f"{escape(item.make)} ({item.vehicle_count})</option>"
                for item in makes
            )
            style_options = "".join(
                f"<option value=\"{escape(item.body_style, quote=True)}\""
                f"{' selected' if item.body_style == selected_style else ''}>"
                f"{escape(item.body_style)} ({item.vehicle_count})</option>"
                for item in styles
            )
            fuel_options = "".join(
                f"<option value=\"{fuel}\"{' selected' if fuel == selected_fuel else ''}>"
                f"{fuel}</option>"
                for fuel in FUELS
            )
            location_options = "".join(
                f"<option value=\"{loc.id}\""
                f"{' selected' if str(loc.id) == selected_location else ''}>"
                f"{escape(loc.name)} ({loc.available_vehicles})</option>"
                for loc in locations
            )
            sort_choices = (
                ("featured", "Featured"),
                ("price_asc", "Price: low to high"),
                ("price_desc", "Price: high to low"),
                ("year_desc", "Newest"),
                ("mileage_asc", "Lowest mileage"),
            )
            sort_options = "".join(
                f"<option value=\"{value}\"{' selected' if value == sort_key else ''}>"
                f"{label}</option>"
                for value, label in sort_choices
            )

            if vehicles:
                vehicle_rows = "".join(
                    "<tr>"
                    f"<td><a href=\"/vehicles/{escape(vehicle.id, quote=True)}\">"
                    f"{vehicle.year} {escape(vehicle.make)} {escape(vehicle.model)}</a>"
                    f"{' ★' if vehicle.featured else ''}</td>"
                    f"<td>{escape(vehicle.body_style)}</td>"
                    f"<td>{escape(vehicle.fuel)}</td>"
                    f"<td>{escape(vehicle.condition)}</td>"
                    f"<td>{vehicle.mileage}</td>"
                    f"<td>{format_dollars(vehicle.price_cents)}</td>"
                    f"<td>{escape(vehicle.location_name)}</td>"
                    "</tr>"
                    for vehicle in vehicles
                )
            else:
                vehicle_rows = "<tr><td colspan=\"7\">No matching vehicles.</td></tr>"

            location_items = "".join(
                f"<li>{escape(loc.name)} — {escape(loc.city)}, {escape(loc.state)} "
                f"({escape(loc.phone)}): {loc.available_vehicles} available</li>"
                for loc in locations
            )

            body = (
                "<h1>Inventory</h1>"
                "<form class=\"inline\" method=\"get\" action=\"/\">"
                f"<select name=\"make\"><option value=\"\">All makes</option>{make_options}</select>"
                f"<select name=\"body_style\"><option value=\"\">All body styles</option>{style_options}</select>"
                f"<select name=\"fuel\"><option value=\"\">All fuels</option>{fuel_options}</select>"
                f"<input type=\"number\" name=\"max_price\" placeholder=\"Max price ($)\" "
                f"value=\"{escape(max_price_str, quote=True)}\" min=\"0\">"
                f"<select name=\"location_id\"><option value=\"\">All locations</option>{location_options}</select>"
                f"<select name=\"sort\">{sort_options}</select>"
                "<button type=\"submit\">Filter</button><a href=\"/\">Reset</a>"
                "</form>"
                "<table><tr><th>Vehicle</th><th>Style</th><th>Fuel</th><th>Condition</th>"
                f"<th>Mileage</th><th>Price</th><th>Location</th></tr>{vehicle_rows}</table>"
                f"<h2>Locations</h2><ul>{location_items}</ul>"
            )
            self._send_html(HTTPStatus.OK, render_page("Inventory", body))

        def _handle_vehicle(self, vehicle_id: str) -> None:
            rows = InventoryClient(conn).get_vehicle(vehicle_id)
            if not rows:
                self._send_text(HTTPStatus.NOT_FOUND, "not found")
                return
            vehicle = rows[0]
            escaped_id = escape(vehicle.id, quote=True)
            title = f"{vehicle.year} {vehicle.make} {vehicle.model}"
            notes_text = escape(vehicle.notes) if vehicle.notes is not None else "None"

            actions_html = ""
            if vehicle.status == "available":
                actions_html = (
                    "<fieldset><legend>Book a Test Drive</legend>"
                    f"<form method=\"post\" action=\"/vehicles/{escaped_id}/test-drives\">"
                    "<label>Name: <input type=\"text\" name=\"name\" required></label>"
                    "<label>Email: <input type=\"email\" name=\"email\" required></label>"
                    "<label>Phone: <input type=\"text\" name=\"phone\"></label>"
                    "<label>When (ISO): <input type=\"text\" name=\"scheduled_for\" "
                    "value=\"2026-03-01T14:00:00Z\" required></label>"
                    "<button type=\"submit\">Schedule</button></form></fieldset>"
                    "<fieldset><legend>Record Sale</legend>"
                    f"<form method=\"post\" action=\"/vehicles/{escaped_id}/sell\">"
                    "<label>Buyer Name: <input type=\"text\" name=\"name\" required></label>"
                    "<label>Buyer Email: <input type=\"email\" name=\"email\" required></label>"
                    "<label>Salesperson ID: <input type=\"number\" name=\"salesperson_id\" "
                    "value=\"1\" required></label>"
                    f"<label>Sale Price ($): <input type=\"number\" name=\"sale_price\" "
                    f"value=\"{vehicle.price_cents // 100}\" required></label>"
                    "<button type=\"submit\">Complete Sale</button></form></fieldset>"
                )

            body = (
                f"<h1>{escape(title)}</h1>"
                f"<p><strong>Status:</strong> {escape(vehicle.status)} | "
                f"<strong>Price:</strong> {format_dollars(vehicle.price_cents)} | "
                f"<strong>Mileage:</strong> {vehicle.mileage} mi</p>"
                f"<p><strong>VIN:</strong> {escape(vehicle.vin)} | "
                f"<strong>Color:</strong> {escape(vehicle.color)} | "
                f"<strong>Condition:</strong> {escape(vehicle.condition)} | "
                f"<strong>Fuel:</strong> {escape(vehicle.fuel)} | "
                f"<strong>Style:</strong> {escape(vehicle.body_style)}</p>"
                f"<p><strong>Notes:</strong> {notes_text}</p>"
                f"<p><strong>Location:</strong> {escape(vehicle.location_name)}, "
                f"{escape(vehicle.location_city)}, {escape(vehicle.location_state)} "
                f"({escape(vehicle.location_phone)})</p>"
                "<fieldset><legend>Update Listing</legend>"
                f"<form method=\"post\" action=\"/vehicles/{escaped_id}/patch\">"
                "<label>Price ($): <input type=\"number\" name=\"price\" "
                "placeholder=\"leave blank to keep\"></label>"
                "<label>Notes: <input type=\"text\" name=\"notes\" "
                "placeholder=\"leave blank to keep\"></label>"
                "<label><input type=\"checkbox\" name=\"clear_notes\" value=\"1\"> Clear notes</label>"
                "<button type=\"submit\">Save</button></form></fieldset>"
                f"{actions_html}"
            )
            self._send_html(HTTPStatus.OK, render_page(title, body))

        def _handle_patch(self, vehicle_id: str, form: dict[str, list[str]]) -> None:
            price_raw = first_param(form, "price").strip()
            price_patch: Any = PatchKeep()
            if price_raw:
                dollars = parse_optional_int(price_raw)
                if dollars is None:
                    self._send_text(HTTPStatus.BAD_REQUEST, "invalid price")
                    return
                price_patch = PatchSet(dollars * 100)

            notes_patch: Any = PatchKeep()
            if first_param(form, "clear_notes") == "1":
                notes_patch = PatchSet(None)
            else:
                notes_raw = first_param(form, "notes").strip()
                if notes_raw:
                    notes_patch = PatchSet(notes_raw)

            patch = VehiclePatch(
                price_cents=price_patch,
                mileage=PatchKeep(),
                featured=PatchKeep(),
                notes=notes_patch,
            )
            InventoryClient(conn).update_vehicle(vehicle_id, patch)
            self._send_redirect(f"/vehicles/{vehicle_id}")

        def _handle_book_test_drive(
            self, vehicle_id: str, form: dict[str, list[str]]
        ) -> None:
            raw_phone = first_param(form, "phone").strip()
            phone = raw_phone if raw_phone else None

            conn.begin()
            try:
                with conn.cursor() as cursor:
                    cursor.execute(
                        "SELECT 1 FROM vehicles WHERE id = %s AND status = 'available' FOR UPDATE",
                        (vehicle_id,),
                    )
                    if cursor.fetchone() is None:
                        conn.rollback()
                        self._send_text(HTTPStatus.CONFLICT, "vehicle is not available")
                        return
                email = first_param(form, "email")
                showroom_client = ShowroomClient(conn)
                showroom_client.upsert_customer(
                    str(uuid.uuid4()),
                    first_param(form, "name"),
                    email,
                    phone,
                )
                customer_id = showroom_client.get_customer_by_email(email)[0].id
                showroom_client.insert_test_drive(
                    str(uuid.uuid4()),
                    vehicle_id,
                    customer_id,
                    None,
                    first_param(form, "scheduled_for"),
                )
                conn.commit()
            except Exception:
                conn.rollback()
                raise
            self._send_redirect("/staff")

        def _handle_sell(self, vehicle_id: str, form: dict[str, list[str]]) -> None:
            salesperson_id = parse_optional_int(first_param(form, "salesperson_id"))
            if salesperson_id is None:
                self._send_text(HTTPStatus.BAD_REQUEST, "invalid salesperson_id")
                return
            sale_dollars = parse_optional_int(first_param(form, "sale_price"))
            if sale_dollars is None:
                self._send_text(HTTPStatus.BAD_REQUEST, "invalid sale_price")
                return

            conn.begin()
            try:
                updated = InventoryClient(conn).mark_vehicle_sold(vehicle_id)
                if updated == 0:
                    conn.rollback()
                    self._send_text(HTTPStatus.CONFLICT, "vehicle is not available")
                    return
                email = first_param(form, "email")
                showroom_client = ShowroomClient(conn)
                showroom_client.upsert_customer(
                    str(uuid.uuid4()),
                    first_param(form, "name"),
                    email,
                    None,
                )
                customer_id = showroom_client.get_customer_by_email(email)[0].id
                SalesClient(conn).record_sale(
                    str(uuid.uuid4()),
                    vehicle_id,
                    customer_id,
                    salesperson_id,
                    sale_dollars * 100,
                )
                showroom_client.cancel_scheduled_test_drives(vehicle_id)
                conn.commit()
            except Exception:
                conn.rollback()
                raise
            self._send_redirect("/staff")

        def _handle_delete_test_drive(self, test_drive_id: str) -> None:
            ShowroomClient(conn).delete_test_drive(test_drive_id)
            self._send_redirect("/staff")

        def _handle_import_makes(self, form: dict[str, list[str]]) -> None:
            raw_rows = first_param(form, "rows")
            makes: list[NewMake] = []
            for raw_line in raw_rows.split("\n"):
                line = raw_line.strip()
                if not line:
                    continue
                fields = line.split(",")
                if len(fields) != 3:
                    self._send_text(HTTPStatus.BAD_REQUEST, f"invalid line: {line}")
                    return
                make_id = parse_optional_int(fields[0])
                name = fields[1].strip()
                country = fields[2].strip()
                if make_id is None or not name or not country:
                    self._send_text(HTTPStatus.BAD_REQUEST, f"invalid line: {line}")
                    return
                makes.append(NewMake(id=make_id, name=name, country=country))
            InventoryClient(conn).import_makes(makes)
            self._send_redirect("/staff")

        def _handle_staff(self, query: dict[str, list[str]]) -> None:
            show_all = first_param(query, "all") == "1"
            sort_key = first_param(query, "sort")
            sort_map = {
                "deals": LeaderboardSort.DEALS_DESC,
                "name": LeaderboardSort.NAME_ASC,
            }
            sort_order = sort_map.get(sort_key, LeaderboardSort.REVENUE_DESC)
            if sort_key not in sort_map:
                sort_key = "revenue"

            drives = ShowroomClient(conn).list_test_drives(None, "scheduled")
            sales_client = SalesClient(conn)
            board = sales_client.salesperson_leaderboard(None, not show_all, sort_order)
            recent = sales_client.recent_sales(10)

            if drives:
                drive_rows = "".join(
                    "<tr>"
                    f"<td>{escape(drive.scheduled_for)}</td>"
                    f"<td><a href=\"/vehicles/{escape(drive.vehicle_id, quote=True)}\">"
                    f"{drive.vehicle_year} {escape(drive.make)} {escape(drive.model)}</a></td>"
                    f"<td>{escape(drive.customer_name)} ({escape(drive.customer_email)})</td>"
                    f"<td>{escape(drive.location_name)}</td>"
                    f"<td>{escape(drive.salesperson_name or 'unassigned')}</td>"
                    f"<td><form method=\"post\" action=\"/test-drives/{escape(str(drive.id))}/delete\">"
                    "<button type=\"submit\">Delete</button></form></td>"
                    "</tr>"
                    for drive in drives
                )
            else:
                drive_rows = "<tr><td colspan=\"6\">No scheduled test drives.</td></tr>"

            toggle_link = (
                f"<a href=\"/staff?sort={sort_key}\">Active only</a>"
                if show_all
                else f"<a href=\"/staff?sort={sort_key}&amp;all=1\">Include inactive</a>"
            )
            board_rows = "".join(
                "<tr>"
                f"<td>{escape(entry.full_name)}</td>"
                f"<td>{escape(entry.location_name)}</td>"
                f"<td>{entry.deals_closed}</td>"
                f"<td>{format_optional_dollars(entry.total_revenue_cents)}</td>"
                "</tr>"
                for entry in board
            )
            if recent:
                sale_rows = "".join(
                    "<tr>"
                    f"<td>{escape(sale.sold_at)}</td>"
                    f"<td>{sale.year} {escape(sale.make)} {escape(sale.model)}</td>"
                    f"<td>{escape(sale.customer_name)}</td>"
                    f"<td>{escape(sale.salesperson_name)}</td>"
                    f"<td>{format_dollars(sale.sale_price_cents)}</td>"
                    "</tr>"
                    for sale in recent
                )
            else:
                sale_rows = "<tr><td colspan=\"5\">No sales yet.</td></tr>"

            body = (
                "<h1>Staff Dashboard</h1>"
                "<h2>Scheduled Test Drives</h2>"
                "<table><tr><th>When</th><th>Vehicle</th><th>Customer</th>"
                f"<th>Location</th><th>Salesperson</th><th>Action</th></tr>{drive_rows}</table>"
                "<h2>Salesperson Leaderboard</h2>"
                "<p>Sort: <a href=\"/staff?sort=revenue\">Revenue</a> | "
                "<a href=\"/staff?sort=deals\">Deals</a> | "
                f"<a href=\"/staff?sort=name\">Name</a> | {toggle_link}</p>"
                "<table><tr><th>Name</th><th>Location</th><th>Deals</th>"
                f"<th>Revenue</th></tr>{board_rows}</table>"
                "<h2>Recent Sales</h2>"
                "<table><tr><th>Sold At</th><th>Vehicle</th><th>Buyer</th>"
                f"<th>Salesperson</th><th>Price</th></tr>{sale_rows}</table>"
                "<h2>Import Makes</h2>"
                "<form method=\"post\" action=\"/makes/import\">"
                "<textarea name=\"rows\" rows=\"3\" cols=\"32\" "
                "placeholder=\"100,Rivian,USA&#10;101,Lucid,USA\"></textarea><br>"
                "<button type=\"submit\">Import</button></form>"
            )
            self._send_html(HTTPStatus.OK, render_page("Staff Dashboard", body))

        def _read_form(self) -> dict[str, list[str]]:
            length = int(self.headers.get("Content-Length", "0"))
            raw_body = self.rfile.read(length).decode("utf-8", errors="replace")
            return parse_qs(raw_body, keep_blank_values=True)

        def _send_html(self, status: HTTPStatus, html_body: str) -> None:
            encoded = html_body.encode("utf-8")
            self.send_response(status)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Content-Length", str(len(encoded)))
            self.end_headers()
            self.wfile.write(encoded)

        def _send_text(self, status: HTTPStatus, message: str) -> None:
            encoded = message.encode("utf-8")
            self.send_response(status)
            self.send_header("Content-Type", "text/plain; charset=utf-8")
            self.send_header("Content-Length", str(len(encoded)))
            self.end_headers()
            self.wfile.write(encoded)

        def _send_redirect(self, location: str) -> None:
            self.send_response(HTTPStatus.SEE_OTHER)
            self.send_header("Location", location)
            self.send_header("Content-Length", "0")
            self.end_headers()

        def log_message(self, format_str: str, *args: object) -> None:
            return

    return DealershipHandler


def parse_addr(raw_addr: str) -> tuple[str, int]:
    host, port_str = raw_addr.rsplit(":", 1)
    return host, int(port_str)


def main() -> None:
    import pymysql

    setup = "--setup" in sys.argv[1:]
    database_url = os.environ.get(
        "DATABASE_URL", "mysql://root@127.0.0.1:3306/car_dealership"
    )
    parsed = urlsplit(database_url)
    client_flag = pymysql.constants.CLIENT.MULTI_STATEMENTS if setup else 0
    conn = pymysql.connect(
        host=parsed.hostname or "127.0.0.1",
        port=parsed.port or 3306,
        user=unquote(parsed.username or "root"),
        password=unquote(parsed.password or ""),
        database=parsed.path.lstrip("/") or "car_dealership",
        autocommit=True,
        client_flag=client_flag,
        charset="utf8mb4",
    )
    try:
        if setup:
            with conn.cursor() as cursor:
                cursor.execute((BASE_DIR / "schema.sql").read_text(encoding="utf-8"))
                while cursor.nextset():
                    pass
                cursor.execute((BASE_DIR / "seed.sql").read_text(encoding="utf-8"))
                while cursor.nextset():
                    pass
        InventoryClient(conn).verify_schema()
        ShowroomClient(conn).verify_schema()
        SalesClient(conn).verify_schema()

        addr = os.environ.get("ADDR", "127.0.0.1:8080")
        server = HTTPServer(parse_addr(addr), make_handler(conn))
        print(f"Listening on http://{addr}", flush=True)
        try:
            server.serve_forever()
        except KeyboardInterrupt:
            pass
        finally:
            server.server_close()
    finally:
        conn.close()


if __name__ == "__main__":
    main()
