import com.sun.net.httpserver.HttpExchange;
import com.sun.net.httpserver.HttpServer;
import java.io.IOException;
import java.io.OutputStream;
import java.net.InetSocketAddress;
import java.net.URI;
import java.net.URLDecoder;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.sql.Connection;
import java.sql.DriverManager;
import java.sql.PreparedStatement;
import java.sql.ResultSet;
import java.sql.SQLException;
import java.sql.Statement;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.UUID;
import rpcql.InventoryClient;
import rpcql.InventoryClient.CountsByBodyStyleRow;
import rpcql.InventoryClient.CountsByMakeRow;
import rpcql.InventoryClient.GetVehicleRow;
import rpcql.InventoryClient.InventoryFilter;
import rpcql.InventoryClient.InventorySort;
import rpcql.InventoryClient.Patch;
import rpcql.InventoryClient.SearchInventoryRow;
import rpcql.InventoryClient.VehiclePatch;
import rpcql.SalesClient;
import rpcql.SalesClient.LeaderboardSort;
import rpcql.SalesClient.RecentSalesRow;
import rpcql.SalesClient.SalespersonLeaderboardRow;
import rpcql.ShowroomClient;
import rpcql.ShowroomClient.ListLocationsRow;
import rpcql.ShowroomClient.ListTestDrivesRow;

/** Minimal car dealership web app using JDK HttpServer and JDBC (MySQL). */
public final class Main {
    private static final List<String> FUELS = List.of("gasoline", "hybrid", "electric", "diesel");
    private static final String PAGE_STYLE =
            "body { font-family: system-ui, sans-serif; max-width: 960px; margin: 1.5rem auto; "
                    + "padding: 0 1rem; line-height: 1.4; }"
                    + "nav { margin-bottom: 1.5rem; border-bottom: 1px solid #ccc; padding-bottom: 0.5rem; }"
                    + "nav a { margin-right: 1rem; }"
                    + "table { border-collapse: collapse; width: 100%; margin: 1rem 0; }"
                    + "th, td { border: 1px solid #ddd; padding: 0.4rem 0.6rem; text-align: left; }"
                    + "form.inline > * { margin-right: 0.5rem; margin-bottom: 0.5rem; }"
                    + "fieldset { margin: 1rem 0; }"
                    + "label { display: inline-block; margin-right: 0.75rem; margin-bottom: 0.4rem; }";

    public static void main(String[] args) throws IOException, SQLException {
        boolean setup = Arrays.asList(args).contains("--setup");
        String databaseUrl = System.getenv("DATABASE_URL");
        if (databaseUrl == null || databaseUrl.isEmpty()) {
            databaseUrl = "jdbc:mysql://127.0.0.1:3306/car_dealership?user=root&allowMultiQueries=true";
        }

        Connection conn = DriverManager.getConnection(databaseUrl);
        conn.setAutoCommit(true);
        if (setup) {
            try (Statement stmt = conn.createStatement()) {
                stmt.execute(Files.readString(Path.of("schema.sql"), StandardCharsets.UTF_8));
                while (stmt.getMoreResults() || stmt.getUpdateCount() != -1) {
                }
                stmt.execute(Files.readString(Path.of("seed.sql"), StandardCharsets.UTF_8));
                while (stmt.getMoreResults() || stmt.getUpdateCount() != -1) {
                }
            }
        }
        new InventoryClient(conn).verifySchema();
        new ShowroomClient(conn).verifySchema();
        new SalesClient(conn).verifySchema();

        String rawAddr = System.getenv("ADDR");
        if (rawAddr == null || rawAddr.isEmpty()) {
            rawAddr = "127.0.0.1:8080";
        }
        HttpServer server = createServer(parseAddr(rawAddr), conn);
        Runtime.getRuntime().addShutdownHook(new Thread(() -> {
            server.stop(0);
            try {
                conn.close();
            } catch (SQLException ignored) {
            }
        }));
        server.start();
        System.out.println("Listening on http://" + rawAddr);
        System.out.flush();
    }

    public static HttpServer createServer(InetSocketAddress addr, Connection conn) throws IOException {
        HttpServer server = HttpServer.create(addr, 0);
        // Single-threaded dispatch shares one JDBC connection without requiring a pool dependency.
        server.setExecutor(null);
        server.createContext("/", exchange -> dispatch(exchange, conn));
        return server;
    }

    private static void dispatch(HttpExchange exchange, Connection conn) throws IOException {
        try {
            String method = exchange.getRequestMethod();
            URI uri = exchange.getRequestURI();
            String path = uri.getRawPath();
            if ("GET".equals(method)) {
                Map<String, String> query = parseQuery(uri.getRawQuery());
                if ("/".equals(path)) {
                    handleIndex(exchange, conn, query);
                } else if ("/staff".equals(path)) {
                    handleStaff(exchange, conn, query);
                } else if (path.startsWith("/vehicles/")) {
                    String vehicleId = decodeComponent(path.substring("/vehicles/".length()));
                    if (vehicleId.isEmpty() || vehicleId.contains("/")) {
                        sendText(exchange, 404, "not found");
                    } else {
                        handleVehicle(exchange, conn, vehicleId);
                    }
                } else {
                    sendText(exchange, 404, "not found");
                }
            } else if ("POST".equals(method)) {
                String rawBody = new String(exchange.getRequestBody().readAllBytes(), StandardCharsets.UTF_8);
                Map<String, String> form = parseQuery(rawBody);
                String trimmed = path.startsWith("/") ? path.substring(1) : path;
                if (trimmed.endsWith("/")) {
                    trimmed = trimmed.substring(0, trimmed.length() - 1);
                }
                String[] parts = trimmed.split("/");
                if (parts.length == 3 && "vehicles".equals(parts[0])) {
                    String vehicleId = decodeComponent(parts[1]);
                    String action = parts[2];
                    switch (action) {
                        case "patch" -> handlePatch(exchange, conn, vehicleId, form);
                        case "test-drives" -> handleBookTestDrive(exchange, conn, vehicleId, form);
                        case "sell" -> handleSell(exchange, conn, vehicleId, form);
                        default -> sendText(exchange, 404, "not found");
                    }
                } else if (parts.length == 3 && "test-drives".equals(parts[0]) && "delete".equals(parts[2])) {
                    String testDriveId = decodeComponent(parts[1]);
                    if (testDriveId.isEmpty()) {
                        sendText(exchange, 404, "not found");
                    } else {
                        handleDeleteTestDrive(exchange, conn, testDriveId);
                    }
                } else if (parts.length == 2 && "makes".equals(parts[0]) && "import".equals(parts[1])) {
                    handleImportMakes(exchange, conn, form);
                } else {
                    sendText(exchange, 404, "not found");
                }
            } else {
                sendText(exchange, 405, "method not allowed");
            }
        } catch (Exception err) {
            sendText(exchange, 500, err.getMessage() != null ? err.getMessage() : err.toString());
        } finally {
            exchange.close();
        }
    }

    private static void handleIndex(HttpExchange exchange, Connection conn, Map<String, String> query)
            throws IOException, SQLException {
        String selectedMake = query.getOrDefault("make", "");
        String selectedStyle = query.getOrDefault("body_style", "");
        String selectedFuel = query.getOrDefault("fuel", "");
        String maxPriceStr = query.getOrDefault("max_price", "");
        String selectedLocation = query.getOrDefault("location_id", "");
        String sortKey = query.getOrDefault("sort", "featured");

        InventorySort sortOrder = switch (sortKey) {
            case "price_asc" -> InventorySort.PRICE_ASC;
            case "price_desc" -> InventorySort.PRICE_DESC;
            case "year_desc" -> InventorySort.YEAR_DESC;
            case "mileage_asc" -> InventorySort.MILEAGE_ASC;
            default -> {
                sortKey = "featured";
                yield InventorySort.FEATURED_FIRST;
            }
        };

        Long maxPriceDollars = parseOptionalLong(maxPriceStr);
        InventoryFilter filter = new InventoryFilter(
                selectedMake.isEmpty() ? List.of() : List.of(selectedMake),
                selectedStyle.isEmpty() ? List.of() : List.of(selectedStyle),
                List.of(),
                selectedFuel.isEmpty() ? List.of() : List.of(selectedFuel),
                parseOptionalLong(selectedLocation),
                null,
                null,
                null,
                maxPriceDollars != null ? maxPriceDollars * 100L : null,
                null,
                false,
                sortOrder,
                null,
                0L);

        InventoryClient inventoryClient = new InventoryClient(conn);
        List<SearchInventoryRow> vehicles = inventoryClient.searchInventory(filter);
        List<CountsByMakeRow> makes = inventoryClient.countsByMake(null);
        List<CountsByBodyStyleRow> styles = inventoryClient.countsByBodyStyle();
        List<ListLocationsRow> locations = new ShowroomClient(conn).listLocations();

        StringBuilder body = new StringBuilder();
        body.append("<h1>Inventory</h1><form class=\"inline\" method=\"get\" action=\"/\">");
        body.append("<select name=\"make\"><option value=\"\">All makes</option>");
        for (CountsByMakeRow item : makes) {
            body.append("<option value=\"").append(escape(item.make())).append("\"");
            if (item.make().equals(selectedMake)) {
                body.append(" selected");
            }
            body.append(">").append(escape(item.make())).append(" (").append(item.vehicleCount()).append(")</option>");
        }
        body.append("</select><select name=\"body_style\"><option value=\"\">All body styles</option>");
        for (CountsByBodyStyleRow item : styles) {
            body.append("<option value=\"").append(escape(item.bodyStyle())).append("\"");
            if (item.bodyStyle().equals(selectedStyle)) {
                body.append(" selected");
            }
            body.append(">").append(escape(item.bodyStyle())).append(" (").append(item.vehicleCount()).append(")</option>");
        }
        body.append("</select><select name=\"fuel\"><option value=\"\">All fuels</option>");
        for (String fuel : FUELS) {
            body.append("<option value=\"").append(fuel).append("\"");
            if (fuel.equals(selectedFuel)) {
                body.append(" selected");
            }
            body.append(">").append(fuel).append("</option>");
        }
        body.append("</select><input type=\"number\" name=\"max_price\" placeholder=\"Max price ($)\" value=\"")
                .append(escape(maxPriceStr))
                .append("\" min=\"0\">");
        body.append("<select name=\"location_id\"><option value=\"\">All locations</option>");
        for (ListLocationsRow loc : locations) {
            String locIdStr = Long.toString(loc.id());
            body.append("<option value=\"").append(locIdStr).append("\"");
            if (locIdStr.equals(selectedLocation)) {
                body.append(" selected");
            }
            body.append(">").append(escape(loc.name())).append(" (").append(loc.availableVehicles()).append(")</option>");
        }
        body.append("</select><select name=\"sort\">");
        appendOption(body, "featured", "Featured", sortKey);
        appendOption(body, "price_asc", "Price: low to high", sortKey);
        appendOption(body, "price_desc", "Price: high to low", sortKey);
        appendOption(body, "year_desc", "Newest", sortKey);
        appendOption(body, "mileage_asc", "Lowest mileage", sortKey);
        body.append("</select><button type=\"submit\">Filter</button><a href=\"/\">Reset</a></form>");

        body.append("<table><tr><th>Vehicle</th><th>Style</th><th>Fuel</th><th>Condition</th>")
                .append("<th>Mileage</th><th>Price</th><th>Location</th></tr>");
        if (vehicles.isEmpty()) {
            body.append("<tr><td colspan=\"7\">No matching vehicles.</td></tr>");
        } else {
            for (SearchInventoryRow vehicle : vehicles) {
                body.append("<tr><td><a href=\"/vehicles/").append(escape(vehicle.id())).append("\">")
                        .append(vehicle.year()).append(" ").append(escape(vehicle.make())).append(" ")
                        .append(escape(vehicle.model())).append("</a>")
                        .append(vehicle.featured() ? " ★" : "")
                        .append("</td><td>").append(escape(vehicle.bodyStyle()))
                        .append("</td><td>").append(escape(vehicle.fuel()))
                        .append("</td><td>").append(escape(vehicle.condition()))
                        .append("</td><td>").append(vehicle.mileage())
                        .append("</td><td>").append(formatDollars(vehicle.priceCents()))
                        .append("</td><td>").append(escape(vehicle.locationName()))
                        .append("</td></tr>");
            }
        }
        body.append("</table><h2>Locations</h2><ul>");
        for (ListLocationsRow loc : locations) {
            body.append("<li>").append(escape(loc.name())).append(" — ")
                    .append(escape(loc.city())).append(", ").append(escape(loc.state()))
                    .append(" (").append(escape(loc.phone())).append("): ")
                    .append(loc.availableVehicles()).append(" available</li>");
        }
        body.append("</ul>");
        sendHtml(exchange, 200, renderPage("Inventory", body.toString()));
    }

    private static void handleVehicle(HttpExchange exchange, Connection conn, String vehicleId)
            throws IOException, SQLException {
        List<GetVehicleRow> rows = new InventoryClient(conn).getVehicle(vehicleId);
        if (rows.isEmpty()) {
            sendText(exchange, 404, "not found");
            return;
        }
        GetVehicleRow vehicle = rows.getFirst();
        String escapedId = escape(vehicle.id());
        String title = vehicle.year() + " " + vehicle.make() + " " + vehicle.model();
        String notesText = vehicle.notes() != null ? escape(vehicle.notes()) : "None";

        StringBuilder body = new StringBuilder();
        body.append("<h1>").append(escape(title)).append("</h1>")
                .append("<p><strong>Status:</strong> ").append(escape(vehicle.status()))
                .append(" | <strong>Price:</strong> ").append(formatDollars(vehicle.priceCents()))
                .append(" | <strong>Mileage:</strong> ").append(vehicle.mileage()).append(" mi</p>")
                .append("<p><strong>VIN:</strong> ").append(escape(vehicle.vin()))
                .append(" | <strong>Color:</strong> ").append(escape(vehicle.color()))
                .append(" | <strong>Condition:</strong> ").append(escape(vehicle.condition()))
                .append(" | <strong>Fuel:</strong> ").append(escape(vehicle.fuel()))
                .append(" | <strong>Style:</strong> ").append(escape(vehicle.bodyStyle())).append("</p>")
                .append("<p><strong>Notes:</strong> ").append(notesText).append("</p>")
                .append("<p><strong>Location:</strong> ").append(escape(vehicle.locationName()))
                .append(", ").append(escape(vehicle.locationCity()))
                .append(", ").append(escape(vehicle.locationState()))
                .append(" (").append(escape(vehicle.locationPhone())).append(")</p>")
                .append("<fieldset><legend>Update Listing</legend>")
                .append("<form method=\"post\" action=\"/vehicles/").append(escapedId).append("/patch\">")
                .append("<label>Price ($): <input type=\"number\" name=\"price\" placeholder=\"leave blank to keep\"></label>")
                .append("<label>Notes: <input type=\"text\" name=\"notes\" placeholder=\"leave blank to keep\"></label>")
                .append("<label><input type=\"checkbox\" name=\"clear_notes\" value=\"1\"> Clear notes</label>")
                .append("<button type=\"submit\">Save</button></form></fieldset>");

        if ("available".equals(vehicle.status())) {
            body.append("<fieldset><legend>Book a Test Drive</legend>")
                    .append("<form method=\"post\" action=\"/vehicles/").append(escapedId).append("/test-drives\">")
                    .append("<label>Name: <input type=\"text\" name=\"name\" required></label>")
                    .append("<label>Email: <input type=\"email\" name=\"email\" required></label>")
                    .append("<label>Phone: <input type=\"text\" name=\"phone\"></label>")
                    .append("<label>When (ISO): <input type=\"text\" name=\"scheduled_for\" value=\"2026-03-01T14:00:00Z\" required></label>")
                    .append("<button type=\"submit\">Schedule</button></form></fieldset>")
                    .append("<fieldset><legend>Record Sale</legend>")
                    .append("<form method=\"post\" action=\"/vehicles/").append(escapedId).append("/sell\">")
                    .append("<label>Buyer Name: <input type=\"text\" name=\"name\" required></label>")
                    .append("<label>Buyer Email: <input type=\"email\" name=\"email\" required></label>")
                    .append("<label>Salesperson ID: <input type=\"number\" name=\"salesperson_id\" value=\"1\" required></label>")
                    .append("<label>Sale Price ($): <input type=\"number\" name=\"sale_price\" value=\"")
                    .append(vehicle.priceCents() / 100L)
                    .append("\" required></label>")
                    .append("<button type=\"submit\">Complete Sale</button></form></fieldset>");
        }
        sendHtml(exchange, 200, renderPage(title, body.toString()));
    }

    private static void handlePatch(
            HttpExchange exchange, Connection conn, String vehicleId, Map<String, String> form)
            throws IOException, SQLException {
        Patch<Long> pricePatch = new Patch.Keep<>();
        String priceRaw = form.getOrDefault("price", "").trim();
        if (!priceRaw.isEmpty()) {
            Long dollars = parseOptionalLong(priceRaw);
            if (dollars == null) {
                sendText(exchange, 400, "invalid price");
                return;
            }
            pricePatch = new Patch.Set<>(dollars * 100L);
        }

        Patch<String> notesPatch = new Patch.Keep<>();
        if ("1".equals(form.get("clear_notes"))) {
            notesPatch = new Patch.Set<>(null);
        } else {
            String notesRaw = form.getOrDefault("notes", "").trim();
            if (!notesRaw.isEmpty()) {
                notesPatch = new Patch.Set<>(notesRaw);
            }
        }

        VehiclePatch patch = new VehiclePatch(
                pricePatch,
                new Patch.Keep<>(),
                new Patch.Keep<>(),
                notesPatch);
        new InventoryClient(conn).updateVehicle(vehicleId, patch);
        sendRedirect(exchange, "/vehicles/" + vehicleId);
    }

    private static void handleBookTestDrive(
            HttpExchange exchange, Connection conn, String vehicleId, Map<String, String> form)
            throws IOException, SQLException {
        String rawPhone = form.getOrDefault("phone", "").trim();
        String phone = rawPhone.isEmpty() ? null : rawPhone;

        boolean committed = false;
        conn.setAutoCommit(false);
        try {
            String lockSql = "SELECT 1 FROM vehicles WHERE id = ? AND status = 'available' FOR UPDATE";
            try (PreparedStatement lockStmt = conn.prepareStatement(lockSql)) {
                lockStmt.setString(1, vehicleId);
                try (ResultSet rs = lockStmt.executeQuery()) {
                    if (!rs.next()) {
                        sendText(exchange, 409, "vehicle is not available");
                        return;
                    }
                }
            }
            String email = form.getOrDefault("email", "");
            ShowroomClient showroomClient = new ShowroomClient(conn);
            showroomClient.upsertCustomer(
                    UUID.randomUUID().toString(),
                    form.getOrDefault("name", ""),
                    email,
                    phone);
            String customerId = showroomClient.getCustomerByEmail(email).getFirst().id();
            showroomClient.insertTestDrive(
                    UUID.randomUUID().toString(),
                    vehicleId,
                    customerId,
                    null,
                    form.getOrDefault("scheduled_for", ""));
            conn.commit();
            committed = true;
        } finally {
            if (!committed) {
                conn.rollback();
            }
            conn.setAutoCommit(true);
        }
        sendRedirect(exchange, "/staff");
    }

    private static void handleSell(
            HttpExchange exchange, Connection conn, String vehicleId, Map<String, String> form)
            throws IOException, SQLException {
        Long salespersonId = parseOptionalLong(form.getOrDefault("salesperson_id", ""));
        if (salespersonId == null) {
            sendText(exchange, 400, "invalid salesperson_id");
            return;
        }
        Long saleDollars = parseOptionalLong(form.getOrDefault("sale_price", ""));
        if (saleDollars == null) {
            sendText(exchange, 400, "invalid sale_price");
            return;
        }

        boolean committed = false;
        conn.setAutoCommit(false);
        try {
            long updated = new InventoryClient(conn).markVehicleSold(vehicleId);
            if (updated == 0) {
                sendText(exchange, 409, "vehicle is not available");
                return;
            }
            String email = form.getOrDefault("email", "");
            ShowroomClient showroomClient = new ShowroomClient(conn);
            showroomClient.upsertCustomer(
                    UUID.randomUUID().toString(),
                    form.getOrDefault("name", ""),
                    email,
                    null);
            String customerId = showroomClient.getCustomerByEmail(email).getFirst().id();
            new SalesClient(conn).recordSale(
                    UUID.randomUUID().toString(),
                    vehicleId,
                    customerId,
                    salespersonId,
                    saleDollars * 100L);
            showroomClient.cancelScheduledTestDrives(vehicleId);
            conn.commit();
            committed = true;
        } finally {
            if (!committed) {
                conn.rollback();
            }
            conn.setAutoCommit(true);
        }
        sendRedirect(exchange, "/staff");
    }

    private static void handleDeleteTestDrive(
            HttpExchange exchange, Connection conn, String testDriveId)
            throws IOException, SQLException {
        new ShowroomClient(conn).deleteTestDrive(testDriveId);
        sendRedirect(exchange, "/staff");
    }

    private static void handleImportMakes(
            HttpExchange exchange, Connection conn, Map<String, String> form)
            throws IOException, SQLException {
        String rawRows = form.getOrDefault("rows", "");
        List<InventoryClient.NewMake> makes = new ArrayList<>();
        for (String rawLine : rawRows.split("\\r?\\n")) {
            String line = rawLine.trim();
            if (line.isEmpty()) {
                continue;
            }
            String[] fields = line.split(",", -1);
            if (fields.length != 3) {
                sendText(exchange, 400, "invalid make row: expected id,name,country");
                return;
            }
            long makeId;
            try {
                makeId = Long.parseLong(fields[0].trim());
            } catch (NumberFormatException ignored) {
                sendText(exchange, 400, "invalid make id");
                return;
            }
            String makeName = fields[1].trim();
            String country = fields[2].trim();
            if (makeName.isEmpty() || country.isEmpty()) {
                sendText(exchange, 400, "invalid make row: name and country must be non-empty");
                return;
            }
            makes.add(new InventoryClient.NewMake(makeId, makeName, country));
        }
        new InventoryClient(conn).importMakes(makes);
        sendRedirect(exchange, "/staff");
    }

    private static void handleStaff(HttpExchange exchange, Connection conn, Map<String, String> query)
            throws IOException, SQLException {
        boolean showAll = "1".equals(query.get("all"));
        String sortKey = query.getOrDefault("sort", "revenue");
        LeaderboardSort sortOrder = switch (sortKey) {
            case "deals" -> LeaderboardSort.DEALS_DESC;
            case "name" -> LeaderboardSort.NAME_ASC;
            default -> {
                sortKey = "revenue";
                yield LeaderboardSort.REVENUE_DESC;
            }
        };

        List<ListTestDrivesRow> drives = new ShowroomClient(conn).listTestDrives(null, "scheduled");
        SalesClient salesClient = new SalesClient(conn);
        List<SalespersonLeaderboardRow> board =
                salesClient.salespersonLeaderboard(null, !showAll, sortOrder);
        List<RecentSalesRow> recent = salesClient.recentSales(10L);

        StringBuilder body = new StringBuilder();
        body.append("<h1>Staff Dashboard</h1><h2>Scheduled Test Drives</h2>")
                .append("<table><tr><th>When</th><th>Vehicle</th><th>Customer</th>")
                .append("<th>Location</th><th>Salesperson</th><th>Action</th></tr>");
        if (drives.isEmpty()) {
            body.append("<tr><td colspan=\"6\">No scheduled test drives.</td></tr>");
        } else {
            for (ListTestDrivesRow drive : drives) {
                body.append("<tr><td>").append(escape(drive.scheduledFor()))
                        .append("</td><td><a href=\"/vehicles/").append(escape(drive.vehicleId()))
                        .append("\">").append(drive.vehicleYear()).append(" ")
                        .append(escape(drive.make())).append(" ").append(escape(drive.model()))
                        .append("</a></td><td>").append(escape(drive.customerName()))
                        .append(" (").append(escape(drive.customerEmail())).append(")")
                        .append("</td><td>").append(escape(drive.locationName()))
                        .append("</td><td>").append(escape(drive.salespersonName() != null ? drive.salespersonName() : "unassigned"))
                        .append("</td><td><form method=\"post\" action=\"/test-drives/")
                        .append(escape(drive.id()))
                        .append("/delete\"><button type=\"submit\">Delete</button></form>")
                        .append("</td></tr>");
            }
        }
        String toggleLink = showAll
                ? "<a href=\"/staff?sort=" + sortKey + "\">Active only</a>"
                : "<a href=\"/staff?sort=" + sortKey + "&amp;all=1\">Include inactive</a>";
        body.append("</table><h2>Salesperson Leaderboard</h2>")
                .append("<p>Sort: <a href=\"/staff?sort=revenue\">Revenue</a> | ")
                .append("<a href=\"/staff?sort=deals\">Deals</a> | ")
                .append("<a href=\"/staff?sort=name\">Name</a> | ").append(toggleLink).append("</p>")
                .append("<table><tr><th>Name</th><th>Location</th><th>Deals</th><th>Revenue</th></tr>");
        for (SalespersonLeaderboardRow entry : board) {
            body.append("<tr><td>").append(escape(entry.fullName()))
                    .append("</td><td>").append(escape(entry.locationName()))
                    .append("</td><td>").append(entry.dealsClosed())
                    .append("</td><td>").append(formatOptionalDollars(entry.totalRevenueCents()))
                    .append("</td></tr>");
        }
        body.append("</table><h2>Recent Sales</h2>")
                .append("<table><tr><th>Sold At</th><th>Vehicle</th><th>Buyer</th>")
                .append("<th>Salesperson</th><th>Price</th></tr>");
        if (recent.isEmpty()) {
            body.append("<tr><td colspan=\"5\">No sales yet.</td></tr>");
        } else {
            for (RecentSalesRow sale : recent) {
                body.append("<tr><td>").append(escape(sale.soldAt()))
                        .append("</td><td>").append(sale.year()).append(" ")
                        .append(escape(sale.make())).append(" ").append(escape(sale.model()))
                        .append("</td><td>").append(escape(sale.customerName()))
                        .append("</td><td>").append(escape(sale.salespersonName()))
                        .append("</td><td>").append(formatDollars(sale.salePriceCents()))
                        .append("</td></tr>");
            }
        }
        body.append("</table><h2>Import Makes</h2>")
                .append("<form method=\"post\" action=\"/makes/import\">")
                .append("<textarea name=\"rows\" rows=\"3\" cols=\"32\" placeholder=\"100,Rivian,USA&#10;101,Lucid,USA\"></textarea>")
                .append("<br><button type=\"submit\">Import</button></form>");
        sendHtml(exchange, 200, renderPage("Staff Dashboard", body.toString()));
    }

    private static void appendOption(StringBuilder sb, String value, String label, String selected) {
        sb.append("<option value=\"").append(value).append("\"");
        if (value.equals(selected)) {
            sb.append(" selected");
        }
        sb.append(">").append(label).append("</option>");
    }

    private static String renderPage(String title, String body) {
        return "<!doctype html><html><head><meta charset=\"utf-8\"><title>"
                + escape(title)
                + " — Car Dealership</title><style>"
                + PAGE_STYLE
                + "</style></head><body>"
                + "<nav><a href=\"/\">Inventory</a><a href=\"/staff\">Staff Dashboard</a></nav>"
                + body
                + "</body></html>";
    }

    private static String formatDollars(long cents) {
        return "$" + (cents / 100L) + "." + String.format("%02d", Math.abs(cents % 100L));
    }

    private static String formatOptionalDollars(Long cents) {
        return cents != null ? formatDollars(cents) : "$0.00";
    }

    private static String escape(String text) {
        if (text == null) {
            return "";
        }
        return text.replace("&", "&amp;")
                .replace("<", "&lt;")
                .replace(">", "&gt;")
                .replace("\"", "&quot;")
                .replace("'", "&#39;");
    }

    private static Map<String, String> parseQuery(String raw) {
        Map<String, String> result = new LinkedHashMap<>();
        if (raw == null || raw.isEmpty()) {
            return result;
        }
        for (String pair : raw.split("&")) {
            if (pair.isEmpty()) {
                continue;
            }
            int eq = pair.indexOf('=');
            if (eq < 0) {
                result.putIfAbsent(decodeForm(pair), "");
            } else {
                result.putIfAbsent(decodeForm(pair.substring(0, eq)), decodeForm(pair.substring(eq + 1)));
            }
        }
        return result;
    }

    private static String decodeForm(String value) {
        return URLDecoder.decode(value, StandardCharsets.UTF_8);
    }

    private static String decodeComponent(String value) {
        return URLDecoder.decode(value.replace("+", "%2B"), StandardCharsets.UTF_8);
    }

    private static Long parseOptionalLong(String raw) {
        String trimmed = raw.trim();
        if (trimmed.isEmpty()) {
            return null;
        }
        try {
            return Long.parseLong(trimmed);
        } catch (NumberFormatException ignored) {
            return null;
        }
    }

    private static InetSocketAddress parseAddr(String rawAddr) {
        int colon = rawAddr.lastIndexOf(':');
        return new InetSocketAddress(rawAddr.substring(0, colon), Integer.parseInt(rawAddr.substring(colon + 1)));
    }

    private static void sendHtml(HttpExchange exchange, int status, String htmlBody) throws IOException {
        byte[] bytes = htmlBody.getBytes(StandardCharsets.UTF_8);
        exchange.getResponseHeaders().set("Content-Type", "text/html; charset=utf-8");
        exchange.sendResponseHeaders(status, bytes.length);
        try (OutputStream out = exchange.getResponseBody()) {
            out.write(bytes);
        }
    }

    private static void sendText(HttpExchange exchange, int status, String message) throws IOException {
        byte[] bytes = message.getBytes(StandardCharsets.UTF_8);
        exchange.getResponseHeaders().set("Content-Type", "text/plain; charset=utf-8");
        exchange.sendResponseHeaders(status, bytes.length);
        try (OutputStream out = exchange.getResponseBody()) {
            out.write(bytes);
        }
    }

    private static void sendRedirect(HttpExchange exchange, String location) throws IOException {
        exchange.getResponseHeaders().set("Location", location);
        exchange.sendResponseHeaders(303, -1);
    }
}
