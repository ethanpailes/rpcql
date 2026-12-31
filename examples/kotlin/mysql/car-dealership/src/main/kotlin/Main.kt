import rpcql.InventoryClient
import rpcql.InventoryClient.CatalogOverview
import rpcql.InventoryClient.GetVehicleRow
import rpcql.InventoryClient.InventoryFilter
import rpcql.InventoryClient.InventorySort
import rpcql.InventoryClient.NewMake
import rpcql.InventoryClient.Patch
import rpcql.InventoryClient.PriceRankedInventoryRow
import rpcql.InventoryClient.SearchInventoryRow
import rpcql.InventoryClient.VehiclePatch
import rpcql.SalesClient
import rpcql.SalesClient.LeaderboardSort
import rpcql.SalesClient.RecentSalesRow
import rpcql.SalesClient.SalespersonLeaderboardRow
import rpcql.ShowroomClient
import rpcql.ShowroomClient.ListLocationsRow
import rpcql.ShowroomClient.RequireLocationRow
import java.nio.charset.StandardCharsets
import java.nio.file.Files
import java.nio.file.Path
import java.sql.Connection
import java.sql.DriverManager
import java.sql.SQLException
import java.util.UUID
import kotlin.math.abs

private const val CAMRY_ID = "00000000-0000-4000-8000-000000000101"
private const val RAV4_ID = "00000000-0000-4000-8000-000000000102"
private const val RIVIAN_ID = "00000000-0000-4000-8000-000000000105"
private const val MISSING_VEHICLE_ID = "00000000-0000-4000-8000-000000000999"
private const val FALLBACK_TEST_DRIVE_ID = "00000000-0000-4000-8000-000000000301"
private const val DOWNTOWN_LOCATION_ID = 1L
private const val MISSING_LOCATION_ID = 999L

data class UpdateVehicleRequest(
    val vehicleId: String,
    val priceCents: Patch<Long> = Patch.Keep,
    val mileage: Patch<Long> = Patch.Keep,
    val featured: Patch<Boolean> = Patch.Keep,
    val notes: Patch<String?> = Patch.Keep,
)

data class BookTestDriveRequest(
    val vehicleId: String,
    val customerName: String,
    val customerEmail: String,
    val customerPhone: String? = null,
    val salespersonId: Long? = null,
    val scheduledFor: String,
)

data class BookTestDriveResponse(
    val testDriveId: String,
    val customerId: String,
)

data class RecordSaleRequest(
    val vehicleId: String,
    val buyerName: String,
    val buyerEmail: String,
    val buyerPhone: String? = null,
    val salespersonId: Long,
    val salePriceCents: Long,
)

data class RecordSaleResponse(
    val saleId: String,
    val customerId: String,
    val cancelledTestDrives: Long,
)

data class GetSalesDashboardRequest(
    val locationId: Long? = null,
    val activeOnly: Boolean = true,
    val sort: LeaderboardSort = LeaderboardSort.REVENUE_DESC,
    val recentLimit: Long = 10L,
)

data class GetSalesDashboardResponse(
    val leaderboard: List<SalespersonLeaderboardRow>,
    val recentSales: List<RecentSalesRow>,
)

fun main(args: Array<String>) {
    val setupFlag = "--setup" in args
    val databaseUrl = System.getenv("DATABASE_URL").orEmpty()
        .ifEmpty { "jdbc:mysql://127.0.0.1:3306/car_dealership?user=root&allowMultiQueries=true" }

    DriverManager.getConnection(databaseUrl).use { connection ->
        connection.autoCommit = true
        if (setupFlag) {
            connection.createStatement().use { statement ->
                statement.execute(Files.readString(Path.of("schema.sql"), StandardCharsets.UTF_8))
                while (statement.moreResults || statement.updateCount != -1) {
                }
                statement.execute(Files.readString(Path.of("seed.sql"), StandardCharsets.UTF_8))
                while (statement.moreResults || statement.updateCount != -1) {
                }
            }
        }
        InventoryClient(connection).verifySchema()
        ShowroomClient(connection).verifySchema()
        SalesClient(connection).verifySchema()

        runDemo(buildServer(connection))
    }
}

private fun buildServer(connection: Connection): RpcServer<Connection> {
    val server = RpcServer(connection)
    server.handle("ListLocations", ::handleListLocations)
    server.handle("GetLocation", ::handleGetLocation)
    server.handle("SearchInventory", ::handleSearchInventory)
    server.handle("GetCatalogOverview", ::handleGetCatalogOverview)
    server.handle("GetPriceRankedInventory", ::handleGetPriceRankedInventory)
    server.handle("GetVehicle", ::handleGetVehicle)
    server.handle("UpdateVehicle", ::handleUpdateVehicle)
    server.handle("ImportMakes", ::handleImportMakes)
    server.handle("BookTestDrive", ::handleBookTestDrive)
    server.handle("CancelTestDrive", ::handleCancelTestDrive)
    server.handle("RecordSale", ::handleRecordSale)
    server.handle("GetSalesDashboard", ::handleGetSalesDashboard)
    return server
}

private fun handleListLocations(
    context: RpcContext,
    connection: Connection,
    request: Unit,
): List<ListLocationsRow> = ShowroomClient(connection).listLocations()

private fun handleGetLocation(
    context: RpcContext,
    connection: Connection,
    locationId: Long,
): RequireLocationRow =
    try {
        ShowroomClient(connection).requireLocation(locationId)
    } catch (err: SQLException) {
        if (isMissingRowError(err.message)) {
            throw RpcException(StatusCode.NOT_FOUND, "location $locationId not found", err)
        }
        throw err
    }

private fun handleSearchInventory(
    context: RpcContext,
    connection: Connection,
    filter: InventoryFilter,
): List<SearchInventoryRow> {
    if (filter.offset < 0L) {
        throw RpcException(StatusCode.INVALID_ARGUMENT, "offset must be non-negative")
    }
    if (filter.limit != null && filter.limit < 0L) {
        throw RpcException(StatusCode.INVALID_ARGUMENT, "limit must be non-negative")
    }
    return InventoryClient(connection).searchInventory(filter)
}

private fun handleGetCatalogOverview(
    context: RpcContext,
    connection: Connection,
    locationId: Long?,
): CatalogOverview = InventoryClient(connection).catalogOverview(locationId)

private fun handleGetPriceRankedInventory(
    context: RpcContext,
    connection: Connection,
    locationId: Long?,
): List<PriceRankedInventoryRow> = InventoryClient(connection).priceRankedInventory(locationId)

private fun handleGetVehicle(
    context: RpcContext,
    connection: Connection,
    rawVehicleId: String,
): GetVehicleRow {
    val vehicleId = requireNonBlank(rawVehicleId, "vehicleId")
    return InventoryClient(connection).getVehicle(vehicleId)
        ?: throw RpcException(StatusCode.NOT_FOUND, "vehicle $vehicleId not found")
}

private fun handleUpdateVehicle(
    context: RpcContext,
    connection: Connection,
    request: UpdateVehicleRequest,
): Long {
    val vehicleId = requireNonBlank(request.vehicleId, "vehicleId")
    if (request.priceCents is Patch.Set && request.priceCents.value < 0L) {
        throw RpcException(StatusCode.INVALID_ARGUMENT, "priceCents must be non-negative")
    }
    if (request.mileage is Patch.Set && request.mileage.value < 0L) {
        throw RpcException(StatusCode.INVALID_ARGUMENT, "mileage must be non-negative")
    }
    val patch = VehiclePatch(
        priceCents = request.priceCents,
        mileage = request.mileage,
        featured = request.featured,
        notes = request.notes,
    )
    val updatedCount = InventoryClient(connection).updateVehicle(vehicleId, patch)
    if (updatedCount == 0L) {
        throw RpcException(StatusCode.NOT_FOUND, "vehicle $vehicleId not found")
    }
    return updatedCount
}

private fun handleImportMakes(
    context: RpcContext,
    connection: Connection,
    makes: List<NewMake>,
): Long {
    if (makes.isEmpty()) {
        return 0L
    }
    for (make in makes) {
        requireNonBlank(make.name, "make.name")
        requireNonBlank(make.country, "make.country")
    }
    return InventoryClient(connection).importMakes(makes)
}

private fun handleBookTestDrive(
    context: RpcContext,
    connection: Connection,
    request: BookTestDriveRequest,
): BookTestDriveResponse {
    val vehicleId = requireNonBlank(request.vehicleId, "vehicleId")
    val customerName = requireNonBlank(request.customerName, "customerName")
    val customerEmail = requireNonBlank(request.customerEmail, "customerEmail")
    val scheduledFor = requireNonBlank(request.scheduledFor, "scheduledFor")
    val customerPhone = request.customerPhone?.trim()?.ifEmpty { null }

    return inTransaction(connection) {
        val lockSql = "SELECT status FROM vehicles WHERE id = ? FOR UPDATE"
        val status = connection.prepareStatement(lockSql).use { lockStatement ->
            lockStatement.setString(1, vehicleId)
            lockStatement.executeQuery().use { resultSet ->
                if (resultSet.next()) resultSet.getString(1) else null
            }
        } ?: throw RpcException(StatusCode.NOT_FOUND, "vehicle $vehicleId not found")
        if (status != "available") {
            throw RpcException(
                StatusCode.FAILED_PRECONDITION,
                "vehicle $vehicleId is $status",
            )
        }
        val showroomClient = ShowroomClient(connection)
        showroomClient.upsertCustomer(
            id = UUID.randomUUID().toString(),
            fullName = customerName,
            email = customerEmail,
            phone = customerPhone,
        )
        val customerId = showroomClient.getCustomerByEmail(customerEmail)?.id
            ?: throw RpcException(
                StatusCode.INTERNAL,
                "customer $customerEmail missing after upsert",
            )
        val testDriveId = UUID.randomUUID().toString()
        showroomClient.insertTestDrive(
            id = testDriveId,
            vehicleId = vehicleId,
            customerId = customerId,
            salespersonId = request.salespersonId,
            scheduledFor = scheduledFor,
        )
        BookTestDriveResponse(testDriveId = testDriveId, customerId = customerId)
    }
}

private fun handleCancelTestDrive(
    context: RpcContext,
    connection: Connection,
    rawTestDriveId: String,
): Long {
    val testDriveId = requireNonBlank(rawTestDriveId, "testDriveId")
    val deletedCount = ShowroomClient(connection).deleteTestDrive(testDriveId)
    if (deletedCount == 0L) {
        throw RpcException(StatusCode.NOT_FOUND, "test drive $testDriveId not found")
    }
    return deletedCount
}

private fun handleRecordSale(
    context: RpcContext,
    connection: Connection,
    request: RecordSaleRequest,
): RecordSaleResponse {
    val vehicleId = requireNonBlank(request.vehicleId, "vehicleId")
    val buyerName = requireNonBlank(request.buyerName, "buyerName")
    val buyerEmail = requireNonBlank(request.buyerEmail, "buyerEmail")
    val buyerPhone = request.buyerPhone?.trim()?.ifEmpty { null }
    if (request.salePriceCents <= 0L) {
        throw RpcException(StatusCode.INVALID_ARGUMENT, "salePriceCents must be positive")
    }

    return inTransaction(connection) {
        val updatedCount = InventoryClient(connection).markVehicleSold(vehicleId)
        if (updatedCount == 0L) {
            throw RpcException(
                StatusCode.FAILED_PRECONDITION,
                "vehicle $vehicleId is not available for sale",
            )
        }
        val showroomClient = ShowroomClient(connection)
        val cancelledTestDrives = showroomClient.cancelScheduledTestDrives(vehicleId)
        showroomClient.upsertCustomer(
            id = UUID.randomUUID().toString(),
            fullName = buyerName,
            email = buyerEmail,
            phone = buyerPhone,
        )
        val customerId = showroomClient.getCustomerByEmail(buyerEmail)?.id
            ?: throw RpcException(
                StatusCode.INTERNAL,
                "customer $buyerEmail missing after upsert",
            )
        val saleId = UUID.randomUUID().toString()
        SalesClient(connection).recordSale(
            id = saleId,
            vehicleId = vehicleId,
            customerId = customerId,
            salespersonId = request.salespersonId,
            salePriceCents = request.salePriceCents,
        )
        RecordSaleResponse(
            saleId = saleId,
            customerId = customerId,
            cancelledTestDrives = cancelledTestDrives,
        )
    }
}

private fun handleGetSalesDashboard(
    context: RpcContext,
    connection: Connection,
    request: GetSalesDashboardRequest,
): GetSalesDashboardResponse {
    if (request.recentLimit < 0L) {
        throw RpcException(StatusCode.INVALID_ARGUMENT, "recentLimit must be non-negative")
    }
    val salesClient = SalesClient(connection)
    val leaderboard = salesClient.salespersonLeaderboard(
        locationId = request.locationId,
        activeOnly = request.activeOnly,
        sort = request.sort,
    )
    val recentSales = salesClient.recentSales(request.recentLimit)
    return GetSalesDashboardResponse(leaderboard = leaderboard, recentSales = recentSales)
}

private fun runDemo(server: RpcServer<Connection>) {
    var requestNumber = 0
    fun nextCtx(): RpcContext {
        requestNumber += 1
        return RpcContext("req-${requestNumber.toString().padStart(2, '0')}")
    }

    show(server.call<Unit, List<ListLocationsRow>>(nextCtx(), "ListLocations", Unit)) { locations ->
        locations.joinToString("; ") { location ->
            "${location.id}:${location.name} (${location.availableVehicles} available)"
        }
    }

    show(server.call<Long, RequireLocationRow>(nextCtx(), "GetLocation", DOWNTOWN_LOCATION_ID)) { location ->
        "${location.name}, ${location.city}, ${location.state} (${location.phone})"
    }

    server.call<Long, RequireLocationRow>(nextCtx(), "GetLocation", MISSING_LOCATION_ID)

    show(
        server.call<InventoryFilter, List<SearchInventoryRow>>(
            nextCtx(),
            "SearchInventory",
            InventoryFilter(
                makes = emptyList(),
                bodyStyles = emptyList(),
                conditions = emptyList(),
                fuelTypes = listOf("hybrid"),
                locationId = null,
                minYear = null,
                maxYear = null,
                minPriceCents = null,
                maxPriceCents = null,
                maxMileage = null,
                includeUnavailable = false,
                sort = InventorySort.PRICE_ASC,
                limit = null,
                offset = 0L,
            ),
        ),
    ) { vehicles ->
        vehicles.joinToString("; ") { vehicle ->
            "${vehicle.year} ${vehicle.make} ${vehicle.model} ${formatDollars(vehicle.priceCents)}"
        }
    }

    show(server.call<Long?, CatalogOverview>(nextCtx(), "GetCatalogOverview", null)) { overview ->
        val featured = overview.featuredPick?.let { pick ->
            "${pick.year} ${pick.make} ${pick.model} (${formatDollars(pick.priceCents)})"
        } ?: "none"
        "makes=${overview.makes.size}, bodyStyles=${overview.bodyStyles.size}, featured=$featured"
    }

    show(server.call<Long?, List<PriceRankedInventoryRow>>(nextCtx(), "GetPriceRankedInventory", null)) { vehicles ->
        vehicles.joinToString("; ") { row ->
            val previous = row.prevPriceCents?.let(::formatDollars) ?: "none"
            val runningTotal = row.runningMakeTotalCents?.let(::formatDollars) ?: "none"
            "#${row.rankInMake} ${row.make} ${row.model} ${formatDollars(row.priceCents)} (prev=$previous, total=$runningTotal)"
        }
    }

    show(server.call<String, GetVehicleRow>(nextCtx(), "GetVehicle", CAMRY_ID)) { vehicle ->
        "${vehicle.year} ${vehicle.make} ${vehicle.model} [${vehicle.status}] ${formatDollars(vehicle.priceCents)}"
    }

    server.call<String, GetVehicleRow>(nextCtx(), "GetVehicle", MISSING_VEHICLE_ID)

    show(
        server.call<UpdateVehicleRequest, Long>(
            nextCtx(),
            "UpdateVehicle",
            UpdateVehicleRequest(
                vehicleId = CAMRY_ID,
                priceCents = Patch.Set(3090000L),
                notes = Patch.Set("Reduced for weekend event."),
            ),
        ),
    ) { updatedCount -> "updated=$updatedCount" }

    show(
        server.call<List<NewMake>, Long>(
            nextCtx(),
            "ImportMakes",
            listOf(
                NewMake(id = 100L, name = "Lucid", country = "USA"),
                NewMake(id = 101L, name = "Toyota", country = "Japan"),
            ),
        ),
    ) { insertedCount -> "inserted=$insertedCount" }

    val booked = show(
        server.call<BookTestDriveRequest, BookTestDriveResponse>(
            nextCtx(),
            "BookTestDrive",
            BookTestDriveRequest(
                vehicleId = RAV4_ID,
                customerName = "Morgan Lee",
                customerEmail = "morgan@example.com",
                customerPhone = "503-555-0177",
                scheduledFor = "2026-03-01T14:00:00Z",
            ),
        ),
    ) { response -> "testDriveId=${response.testDriveId}, customerId=${response.customerId}" }

    val testDriveId = booked?.testDriveId ?: FALLBACK_TEST_DRIVE_ID
    show(server.call<String, Long>(nextCtx(), "CancelTestDrive", testDriveId)) { deletedCount ->
        "deleted=$deletedCount"
    }

    val saleRequest = RecordSaleRequest(
        vehicleId = RIVIAN_ID,
        buyerName = "Morgan Lee",
        buyerEmail = "morgan@example.com",
        salespersonId = 2L,
        salePriceCents = 7850000L,
    )
    show(server.call<RecordSaleRequest, RecordSaleResponse>(nextCtx(), "RecordSale", saleRequest)) { response ->
        "saleId=${response.saleId}, customerId=${response.customerId}, cancelledTestDrives=${response.cancelledTestDrives}"
    }

    server.call<RecordSaleRequest, RecordSaleResponse>(nextCtx(), "RecordSale", saleRequest)

    show(
        server.call<GetSalesDashboardRequest, GetSalesDashboardResponse>(
            nextCtx(),
            "GetSalesDashboard",
            GetSalesDashboardRequest(
                activeOnly = true,
                sort = LeaderboardSort.REVENUE_DESC,
                recentLimit = 5L,
            ),
        ),
    ) { response ->
        val leaders = response.leaderboard.joinToString("; ") { entry ->
            val revenue = entry.totalRevenueCents?.let(::formatDollars) ?: "$0.00"
            "${entry.fullName}: ${entry.dealsClosed} deals ($revenue)"
        }
        "recentSales=${response.recentSales.size}, leaderboard=[$leaders]"
    }
}

private inline fun <T> show(result: RpcResult<T>, format: (T) -> String): T? =
    when (result) {
        is RpcResult.Ok -> {
            println("  ${format(result.value)}")
            result.value
        }
        is RpcResult.Err -> null
    }

private inline fun <T> inTransaction(connection: Connection, block: () -> T): T {
    connection.autoCommit = false
    var committed = false
    try {
        val result = block()
        connection.commit()
        committed = true
        return result
    } finally {
        if (!committed) {
            runCatching { connection.rollback() }
        }
        runCatching { connection.autoCommit = true }
    }
}

private fun requireNonBlank(value: String, fieldName: String): String {
    val trimmed = value.trim()
    if (trimmed.isEmpty()) {
        throw RpcException(StatusCode.INVALID_ARGUMENT, "$fieldName is required")
    }
    return trimmed
}

private fun isMissingRowError(message: String?): Boolean {
    if (message == null) return false
    return "expected exactly 1 row, got 0" in message || "returned no row" in message
}

private fun formatDollars(cents: Long): String {
    val sign = if (cents < 0L) "-" else ""
    val absoluteCents = abs(cents)
    return "$sign$${absoluteCents / 100L}.${(absoluteCents % 100L).toString().padStart(2, '0')}"
}
