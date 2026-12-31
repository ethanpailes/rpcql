import com.sun.net.httpserver.HttpExchange
import com.sun.net.httpserver.HttpServer
import rpcql.InventoryClient
import rpcql.InventoryClient.InventoryFilter
import rpcql.InventoryClient.InventorySort
import rpcql.InventoryClient.NewMake
import rpcql.InventoryClient.Patch
import rpcql.InventoryClient.VehiclePatch
import rpcql.SalesClient
import rpcql.SalesClient.LeaderboardSort
import rpcql.ShowroomClient
import java.net.InetSocketAddress
import java.net.URLDecoder
import java.nio.charset.StandardCharsets
import java.nio.file.Files
import java.nio.file.Path
import java.sql.Connection
import java.sql.DriverManager
import java.util.UUID
import kotlin.math.abs

private val FUELS = listOf("gasoline", "hybrid", "electric", "diesel")

private const val PAGE_STYLE =
    "body { font-family: system-ui, sans-serif; max-width: 960px; margin: 1.5rem auto; " +
        "padding: 0 1rem; line-height: 1.4; }" +
        "nav { margin-bottom: 1.5rem; border-bottom: 1px solid #ccc; padding-bottom: 0.5rem; }" +
        "nav a { margin-right: 1rem; }" +
        "table { border-collapse: collapse; width: 100%; margin: 1rem 0; }" +
        "th, td { border: 1px solid #ddd; padding: 0.4rem 0.6rem; text-align: left; }" +
        "form.inline > * { margin-right: 0.5rem; margin-bottom: 0.5rem; }" +
        "fieldset { margin: 1rem 0; }" +
        "label { display: inline-block; margin-right: 0.75rem; margin-bottom: 0.4rem; }"

fun main(args: Array<String>) {
    val setup = "--setup" in args
    val databaseUrl = System.getenv("DATABASE_URL").orEmpty()
        .ifEmpty { "jdbc:mysql://127.0.0.1:3306/car_dealership?user=root&allowMultiQueries=true" }

    val conn = DriverManager.getConnection(databaseUrl)
    conn.autoCommit = true
    if (setup) {
        conn.createStatement().use { stmt ->
            stmt.execute(Files.readString(Path.of("schema.sql"), StandardCharsets.UTF_8))
            while (stmt.moreResults || stmt.updateCount != -1) {
            }
            stmt.execute(Files.readString(Path.of("seed.sql"), StandardCharsets.UTF_8))
            while (stmt.moreResults || stmt.updateCount != -1) {
            }
        }
    }
    InventoryClient(conn).verifySchema()
    ShowroomClient(conn).verifySchema()
    SalesClient(conn).verifySchema()

    val rawAddr = System.getenv("ADDR").orEmpty().ifEmpty { "127.0.0.1:8080" }
    val server = createServer(parseAddr(rawAddr), conn)
    Runtime.getRuntime().addShutdownHook(Thread {
        server.stop(0)
        runCatching { conn.close() }
    })
    server.start()
    println("Listening on http://$rawAddr")
    System.out.flush()
}

fun createServer(addr: InetSocketAddress, conn: Connection): HttpServer {
    val server = HttpServer.create(addr, 0)
    // Single-threaded dispatch shares one JDBC connection without requiring a pool dependency.
    server.executor = null
    server.createContext("/") { exchange -> dispatch(exchange, conn) }
    return server
}

private inline fun inTransaction(conn: Connection, block: () -> Boolean) {
    var committed = false
    conn.autoCommit = false
    try {
        if (block()) {
            conn.commit()
            committed = true
        }
    } finally {
        if (!committed) {
            conn.rollback()
        }
        conn.autoCommit = true
    }
}

private fun dispatch(exchange: HttpExchange, conn: Connection) {
    try {
        val uri = exchange.requestURI
        val path = uri.rawPath
        when (exchange.requestMethod) {
            "GET" -> {
                val query = parseQuery(uri.rawQuery)
                when {
                    path == "/" -> handleIndex(exchange, conn, query)
                    path == "/staff" -> handleStaff(exchange, conn, query)
                    path.startsWith("/vehicles/") -> {
                        val vehicleId = decodeComponent(path.removePrefix("/vehicles/"))
                        if (vehicleId.isEmpty() || '/' in vehicleId) {
                            sendText(exchange, 404, "not found")
                        } else {
                            handleVehicle(exchange, conn, vehicleId)
                        }
                    }
                    else -> sendText(exchange, 404, "not found")
                }
            }
            "POST" -> {
                val rawBody = String(exchange.requestBody.readAllBytes(), StandardCharsets.UTF_8)
                val form = parseQuery(rawBody)
                val parts = path.trim('/').split('/').filter { it.isNotEmpty() }
                when {
                    parts.size == 3 && parts[0] == "vehicles" -> {
                        val vehicleId = decodeComponent(parts[1])
                        when (parts[2]) {
                            "patch" -> handlePatch(exchange, conn, vehicleId, form)
                            "test-drives" -> handleBookTestDrive(exchange, conn, vehicleId, form)
                            "sell" -> handleSell(exchange, conn, vehicleId, form)
                            else -> sendText(exchange, 404, "not found")
                        }
                    }
                    parts.size == 3 && parts[0] == "test-drives" && parts[2] == "delete" -> {
                        handleDeleteTestDrive(exchange, conn, decodeComponent(parts[1]))
                    }
                    parts.size == 2 && parts[0] == "makes" && parts[1] == "import" -> {
                        handleImportMakes(exchange, conn, form)
                    }
                    else -> sendText(exchange, 404, "not found")
                }
            }
            else -> sendText(exchange, 405, "method not allowed")
        }
    } catch (err: Exception) {
        sendText(exchange, 500, err.message ?: err.toString())
    } finally {
        exchange.close()
    }
}

private fun handleIndex(exchange: HttpExchange, conn: Connection, query: Map<String, String>) {
    val selectedMake = query["make"].orEmpty()
    val selectedStyle = query["body_style"].orEmpty()
    val selectedFuel = query["fuel"].orEmpty()
    val maxPriceStr = query["max_price"].orEmpty()
    val selectedLocation = query["location_id"].orEmpty()
    val (sortKey, sortOrder) = when (query["sort"].orEmpty()) {
        "price_asc" -> "price_asc" to InventorySort.PRICE_ASC
        "price_desc" -> "price_desc" to InventorySort.PRICE_DESC
        "year_desc" -> "year_desc" to InventorySort.YEAR_DESC
        "mileage_asc" -> "mileage_asc" to InventorySort.MILEAGE_ASC
        else -> "featured" to InventorySort.FEATURED_FIRST
    }

    val filter = InventoryFilter(
        makes = if (selectedMake.isEmpty()) emptyList() else listOf(selectedMake),
        bodyStyles = if (selectedStyle.isEmpty()) emptyList() else listOf(selectedStyle),
        conditions = emptyList(),
        fuelTypes = if (selectedFuel.isEmpty()) emptyList() else listOf(selectedFuel),
        locationId = selectedLocation.trim().toLongOrNull(),
        minYear = null,
        maxYear = null,
        minPriceCents = null,
        maxPriceCents = maxPriceStr.trim().toLongOrNull()?.times(100L),
        maxMileage = null,
        includeUnavailable = false,
        sort = sortOrder,
        limit = null,
        offset = 0L,
    )

    val inventoryClient = InventoryClient(conn)
    val vehicles = inventoryClient.searchInventory(filter)
    val makes = inventoryClient.countsByMake(null)
    val styles = inventoryClient.countsByBodyStyle()
    val locations = ShowroomClient(conn).listLocations()

    val body = buildString {
        append("""<h1>Inventory</h1><form class="inline" method="get" action="/">""")
        append("""<select name="make"><option value="">All makes</option>""")
        for (item in makes) {
            val sel = if (item.make == selectedMake) " selected" else ""
            append("""<option value="${escape(item.make)}"$sel>${escape(item.make)} (${item.vehicleCount})</option>""")
        }
        append("""</select><select name="body_style"><option value="">All body styles</option>""")
        for (item in styles) {
            val sel = if (item.bodyStyle == selectedStyle) " selected" else ""
            append("""<option value="${escape(item.bodyStyle)}"$sel>${escape(item.bodyStyle)} (${item.vehicleCount})</option>""")
        }
        append("""</select><select name="fuel"><option value="">All fuels</option>""")
        for (fuel in FUELS) {
            val sel = if (fuel == selectedFuel) " selected" else ""
            append("""<option value="$fuel"$sel>$fuel</option>""")
        }
        append("""</select><input type="number" name="max_price" placeholder="Max price ($)" value="${escape(maxPriceStr)}" min="0">""")
        append("""<select name="location_id"><option value="">All locations</option>""")
        for (loc in locations) {
            val sel = if (loc.id.toString() == selectedLocation) " selected" else ""
            append("""<option value="${loc.id}"$sel>${escape(loc.name)} (${loc.availableVehicles})</option>""")
        }
        append("""</select><select name="sort">""")
        for ((value, label) in listOf(
            "featured" to "Featured",
            "price_asc" to "Price: low to high",
            "price_desc" to "Price: high to low",
            "year_desc" to "Newest",
            "mileage_asc" to "Lowest mileage",
        )) {
            val sel = if (value == sortKey) " selected" else ""
            append("""<option value="$value"$sel>$label</option>""")
        }
        append("""</select><button type="submit">Filter</button><a href="/">Reset</a></form>""")

        append("<table><tr><th>Vehicle</th><th>Style</th><th>Fuel</th><th>Condition</th><th>Mileage</th><th>Price</th><th>Location</th></tr>")
        if (vehicles.isEmpty()) {
            append("""<tr><td colspan="7">No matching vehicles.</td></tr>""")
        } else {
            for (vehicle in vehicles) {
                val star = if (vehicle.featured) " ★" else ""
                append(
                    """<tr><td><a href="/vehicles/${escape(vehicle.id)}">${vehicle.year} ${escape(vehicle.make)} ${escape(vehicle.model)}</a>$star</td>""" +
                        "<td>${escape(vehicle.bodyStyle)}</td><td>${escape(vehicle.fuel)}</td>" +
                        "<td>${escape(vehicle.condition)}</td><td>${vehicle.mileage}</td>" +
                        "<td>${formatDollars(vehicle.priceCents)}</td><td>${escape(vehicle.locationName)}</td></tr>"
                )
            }
        }
        append("</table><h2>Locations</h2><ul>")
        for (loc in locations) {
            append("<li>${escape(loc.name)} — ${escape(loc.city)}, ${escape(loc.state)} (${escape(loc.phone)}): ${loc.availableVehicles} available</li>")
        }
        append("</ul>")
    }
    sendHtml(exchange, 200, renderPage("Inventory", body))
}

private fun handleVehicle(exchange: HttpExchange, conn: Connection, vehicleId: String) {
    val vehicle = InventoryClient(conn).getVehicle(vehicleId).firstOrNull()
    if (vehicle == null) {
        sendText(exchange, 404, "not found")
        return
    }
    val escapedId = escape(vehicle.id)
    val title = "${vehicle.year} ${vehicle.make} ${vehicle.model}"
    val notesText = vehicle.notes?.let(::escape) ?: "None"
    val body = buildString {
        append("<h1>${escape(title)}</h1>")
        append("<p><strong>Status:</strong> ${escape(vehicle.status)} | <strong>Price:</strong> ${formatDollars(vehicle.priceCents)} | <strong>Mileage:</strong> ${vehicle.mileage} mi</p>")
        append("<p><strong>VIN:</strong> ${escape(vehicle.vin)} | <strong>Color:</strong> ${escape(vehicle.color)} | <strong>Condition:</strong> ${escape(vehicle.condition)} | <strong>Fuel:</strong> ${escape(vehicle.fuel)} | <strong>Style:</strong> ${escape(vehicle.bodyStyle)}</p>")
        append("<p><strong>Notes:</strong> $notesText</p>")
        append("<p><strong>Location:</strong> ${escape(vehicle.locationName)}, ${escape(vehicle.locationCity)}, ${escape(vehicle.locationState)} (${escape(vehicle.locationPhone)})</p>")
        append(
            """<fieldset><legend>Update Listing</legend>""" +
                """<form method="post" action="/vehicles/$escapedId/patch">""" +
                """<label>Price ($): <input type="number" name="price" placeholder="leave blank to keep"></label>""" +
                """<label>Notes: <input type="text" name="notes" placeholder="leave blank to keep"></label>""" +
                """<label><input type="checkbox" name="clear_notes" value="1"> Clear notes</label>""" +
                """<button type="submit">Save</button></form></fieldset>"""
        )
        if (vehicle.status == "available") {
            append(
                """<fieldset><legend>Book a Test Drive</legend>""" +
                    """<form method="post" action="/vehicles/$escapedId/test-drives">""" +
                    """<label>Name: <input type="text" name="name" required></label>""" +
                    """<label>Email: <input type="email" name="email" required></label>""" +
                    """<label>Phone: <input type="text" name="phone"></label>""" +
                    """<label>When (ISO): <input type="text" name="scheduled_for" value="2026-03-01T14:00:00Z" required></label>""" +
                    """<button type="submit">Schedule</button></form></fieldset>""" +
                    """<fieldset><legend>Record Sale</legend>""" +
                    """<form method="post" action="/vehicles/$escapedId/sell">""" +
                    """<label>Buyer Name: <input type="text" name="name" required></label>""" +
                    """<label>Buyer Email: <input type="email" name="email" required></label>""" +
                    """<label>Salesperson ID: <input type="number" name="salesperson_id" value="1" required></label>""" +
                    """<label>Sale Price ($): <input type="number" name="sale_price" value="${vehicle.priceCents / 100L}" required></label>""" +
                    """<button type="submit">Complete Sale</button></form></fieldset>"""
            )
        }
    }
    sendHtml(exchange, 200, renderPage(title, body))
}

private fun handlePatch(
    exchange: HttpExchange,
    conn: Connection,
    vehicleId: String,
    form: Map<String, String>,
) {
    val priceRaw = form["price"].orEmpty().trim()
    val pricePatch: Patch<Long> = if (priceRaw.isEmpty()) {
        Patch.Keep
    } else {
        val dollars = priceRaw.toLongOrNull()
        if (dollars == null) {
            sendText(exchange, 400, "invalid price")
            return
        }
        Patch.Set(dollars * 100L)
    }

    val notesRaw = form["notes"].orEmpty().trim()
    val notesPatch: Patch<String?> = when {
        form["clear_notes"] == "1" -> Patch.Set(null)
        notesRaw.isNotEmpty() -> Patch.Set(notesRaw)
        else -> Patch.Keep
    }

    InventoryClient(conn).updateVehicle(
        vehicleId,
        VehiclePatch(
            priceCents = pricePatch,
            mileage = Patch.Keep,
            featured = Patch.Keep,
            notes = notesPatch,
        ),
    )
    sendRedirect(exchange, "/vehicles/$vehicleId")
}

private fun handleBookTestDrive(
    exchange: HttpExchange,
    conn: Connection,
    vehicleId: String,
    form: Map<String, String>,
) {
    val phone = form["phone"].orEmpty().trim().ifEmpty { null }
    var booked = false
    inTransaction(conn) {
        val lockSql = "SELECT 1 FROM vehicles WHERE id = ? AND status = 'available' FOR UPDATE"
        val available = conn.prepareStatement(lockSql).use { lockStmt ->
            lockStmt.setString(1, vehicleId)
            lockStmt.executeQuery().use { rs -> rs.next() }
        }
        if (!available) {
            sendText(exchange, 409, "vehicle is not available")
            return@inTransaction false
        }
        val email = form["email"].orEmpty()
        val showroomClient = ShowroomClient(conn)
        showroomClient.upsertCustomer(
            UUID.randomUUID().toString(),
            form["name"].orEmpty(),
            email,
            phone,
        )
        val customerId = showroomClient.getCustomerByEmail(email).first().id
        showroomClient.insertTestDrive(
            UUID.randomUUID().toString(),
            vehicleId,
            customerId,
            null,
            form["scheduled_for"].orEmpty(),
        )
        booked = true
        true
    }
    if (booked) {
        sendRedirect(exchange, "/staff")
    }
}

private fun handleSell(
    exchange: HttpExchange,
    conn: Connection,
    vehicleId: String,
    form: Map<String, String>,
) {
    val salespersonId = form["salesperson_id"].orEmpty().trim().toLongOrNull()
    if (salespersonId == null) {
        sendText(exchange, 400, "invalid salesperson_id")
        return
    }
    val saleDollars = form["sale_price"].orEmpty().trim().toLongOrNull()
    if (saleDollars == null) {
        sendText(exchange, 400, "invalid sale_price")
        return
    }

    var sold = false
    inTransaction(conn) {
        val updated = InventoryClient(conn).markVehicleSold(vehicleId)
        if (updated == 0L) {
            sendText(exchange, 409, "vehicle is not available")
            return@inTransaction false
        }
        val email = form["email"].orEmpty()
        val showroomClient = ShowroomClient(conn)
        showroomClient.upsertCustomer(
            UUID.randomUUID().toString(),
            form["name"].orEmpty(),
            email,
            null,
        )
        val customerId = showroomClient.getCustomerByEmail(email).first().id
        SalesClient(conn).recordSale(
            UUID.randomUUID().toString(),
            vehicleId,
            customerId,
            salespersonId,
            saleDollars * 100L,
        )
        showroomClient.cancelScheduledTestDrives(vehicleId)
        sold = true
        true
    }
    if (sold) {
        sendRedirect(exchange, "/staff")
    }
}

private fun handleDeleteTestDrive(
    exchange: HttpExchange,
    conn: Connection,
    testDriveId: String,
) {
    ShowroomClient(conn).deleteTestDrive(testDriveId)
    sendRedirect(exchange, "/staff")
}

private fun handleImportMakes(
    exchange: HttpExchange,
    conn: Connection,
    form: Map<String, String>,
) {
    val makes = ArrayList<NewMake>()
    for (rawLine in form["rows"].orEmpty().lineSequence()) {
        val line = rawLine.trim()
        if (line.isEmpty()) continue
        val fields = line.split(',')
        if (fields.size != 3) {
            sendText(exchange, 400, "invalid make row: $line")
            return
        }
        val makeId = fields[0].trim().toLongOrNull()
        val name = fields[1].trim()
        val country = fields[2].trim()
        if (makeId == null || name.isEmpty() || country.isEmpty()) {
            sendText(exchange, 400, "invalid make row: $line")
            return
        }
        makes.add(NewMake(makeId, name, country))
    }
    InventoryClient(conn).importMakes(makes)
    sendRedirect(exchange, "/staff")
}

private fun handleStaff(exchange: HttpExchange, conn: Connection, query: Map<String, String>) {
    val showAll = query["all"] == "1"
    val (sortKey, sortOrder) = when (query["sort"]) {
        "deals" -> "deals" to LeaderboardSort.DEALS_DESC
        "name" -> "name" to LeaderboardSort.NAME_ASC
        else -> "revenue" to LeaderboardSort.REVENUE_DESC
    }

    val drives = ShowroomClient(conn).listTestDrives(null, "scheduled")
    val salesClient = SalesClient(conn)
    val board = salesClient.salespersonLeaderboard(null, !showAll, sortOrder)
    val recent = salesClient.recentSales(10L)

    val body = buildString {
        append("<h1>Staff Dashboard</h1><h2>Scheduled Test Drives</h2>")
        append("<table><tr><th>When</th><th>Vehicle</th><th>Customer</th><th>Location</th><th>Salesperson</th><th>Action</th></tr>")
        if (drives.isEmpty()) {
            append("""<tr><td colspan="6">No scheduled test drives.</td></tr>""")
        } else {
            for (drive in drives) {
                append(
                    "<tr><td>${escape(drive.scheduledFor)}</td>" +
                        """<td><a href="/vehicles/${escape(drive.vehicleId)}">${drive.vehicleYear} ${escape(drive.make)} ${escape(drive.model)}</a></td>""" +
                        "<td>${escape(drive.customerName)} (${escape(drive.customerEmail)})</td>" +
                        "<td>${escape(drive.locationName)}</td>" +
                        "<td>${escape(drive.salespersonName ?: "unassigned")}</td>" +
                        """<td><form method="post" action="/test-drives/${escape(drive.id)}/delete"><button type="submit">Delete</button></form></td></tr>"""
                )
            }
        }
        val toggleLink = if (showAll) {
            """<a href="/staff?sort=$sortKey">Active only</a>"""
        } else {
            """<a href="/staff?sort=$sortKey&amp;all=1">Include inactive</a>"""
        }
        append("</table><h2>Salesperson Leaderboard</h2>")
        append("""<p>Sort: <a href="/staff?sort=revenue">Revenue</a> | <a href="/staff?sort=deals">Deals</a> | <a href="/staff?sort=name">Name</a> | $toggleLink</p>""")
        append("<table><tr><th>Name</th><th>Location</th><th>Deals</th><th>Revenue</th></tr>")
        for (entry in board) {
            val revenue = entry.totalRevenueCents?.let(::formatDollars) ?: "$0.00"
            append("<tr><td>${escape(entry.fullName)}</td><td>${escape(entry.locationName)}</td><td>${entry.dealsClosed}</td><td>$revenue</td></tr>")
        }
        append("</table><h2>Recent Sales</h2>")
        append("<table><tr><th>Sold At</th><th>Vehicle</th><th>Buyer</th><th>Salesperson</th><th>Price</th></tr>")
        if (recent.isEmpty()) {
            append("""<tr><td colspan="5">No sales yet.</td></tr>""")
        } else {
            for (sale in recent) {
                append(
                    "<tr><td>${escape(sale.soldAt)}</td>" +
                        "<td>${sale.year} ${escape(sale.make)} ${escape(sale.model)}</td>" +
                        "<td>${escape(sale.customerName)}</td><td>${escape(sale.salespersonName)}</td>" +
                        "<td>${formatDollars(sale.salePriceCents)}</td></tr>"
                )
            }
        }
        append(
            """</table><h2>Import Makes</h2>""" +
                """<form method="post" action="/makes/import"><textarea name="rows" rows="3" cols="32" placeholder="100,Rivian,USA&#10;101,Lucid,USA"></textarea><br><button type="submit">Import</button></form>"""
        )
    }
    sendHtml(exchange, 200, renderPage("Staff Dashboard", body))
}

private fun renderPage(title: String, body: String): String =
    """<!doctype html><html><head><meta charset="utf-8"><title>${escape(title)} — Car Dealership</title>""" +
        """<style>$PAGE_STYLE</style></head><body>""" +
        """<nav><a href="/">Inventory</a><a href="/staff">Staff Dashboard</a></nav>$body</body></html>"""

private fun formatDollars(cents: Long): String =
    "$${cents / 100L}.${abs(cents % 100L).toString().padStart(2, '0')}"

private fun escape(text: String): String = text
    .replace("&", "&amp;")
    .replace("<", "&lt;")
    .replace(">", "&gt;")
    .replace("\"", "&quot;")
    .replace("'", "&#39;")

private fun parseQuery(raw: String?): Map<String, String> {
    if (raw.isNullOrEmpty()) return emptyMap()
    val result = LinkedHashMap<String, String>()
    for (pair in raw.split('&')) {
        if (pair.isEmpty()) continue
        val eq = pair.indexOf('=')
        if (eq < 0) {
            result.putIfAbsent(decodeForm(pair), "")
        } else {
            result.putIfAbsent(decodeForm(pair.substring(0, eq)), decodeForm(pair.substring(eq + 1)))
        }
    }
    return result
}

private fun decodeForm(value: String): String = URLDecoder.decode(value, StandardCharsets.UTF_8)

private fun decodeComponent(value: String): String =
    URLDecoder.decode(value.replace("+", "%2B"), StandardCharsets.UTF_8)

private fun parseAddr(rawAddr: String): InetSocketAddress {
    val colon = rawAddr.lastIndexOf(':')
    return InetSocketAddress(rawAddr.substring(0, colon), rawAddr.substring(colon + 1).toInt())
}

private fun sendHtml(exchange: HttpExchange, status: Int, htmlBody: String) {
    val bytes = htmlBody.toByteArray(StandardCharsets.UTF_8)
    exchange.responseHeaders.set("Content-Type", "text/html; charset=utf-8")
    exchange.sendResponseHeaders(status, bytes.size.toLong())
    exchange.responseBody.use { it.write(bytes) }
}

private fun sendText(exchange: HttpExchange, status: Int, message: String) {
    val bytes = message.toByteArray(StandardCharsets.UTF_8)
    exchange.responseHeaders.set("Content-Type", "text/plain; charset=utf-8")
    exchange.sendResponseHeaders(status, bytes.size.toLong())
    exchange.responseBody.use { it.write(bytes) }
}

private fun sendRedirect(exchange: HttpExchange, location: String) {
    exchange.responseHeaders.set("Location", location)
    exchange.sendResponseHeaders(303, -1L)
}
