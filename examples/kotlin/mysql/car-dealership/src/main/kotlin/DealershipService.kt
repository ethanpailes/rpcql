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
import java.sql.Connection
import java.sql.SQLException
import java.util.UUID

data class SearchInventoryRequest(
    val makes: List<String> = emptyList(),
    val bodyStyles: List<String> = emptyList(),
    val conditions: List<String> = emptyList(),
    val fuelTypes: List<String> = emptyList(),
    val locationId: Long? = null,
    val minYear: Long? = null,
    val maxYear: Long? = null,
    val minPriceCents: Long? = null,
    val maxPriceCents: Long? = null,
    val maxMileage: Long? = null,
    val includeUnavailable: Boolean = false,
    val sort: InventorySort = InventorySort.FEATURED_FIRST,
    val limit: Long? = null,
    val offset: Long = 0L,
)

data class SearchInventoryResponse(val vehicles: List<SearchInventoryRow>)

data class GetCatalogOverviewRequest(val locationId: Long? = null)

data class GetCatalogOverviewResponse(val overview: CatalogOverview)

data class GetPriceRankedInventoryRequest(val locationId: Long? = null)

data class GetPriceRankedInventoryResponse(val vehicles: List<PriceRankedInventoryRow>)

data class GetVehicleRequest(val vehicleId: String)

data class GetVehicleResponse(val vehicle: GetVehicleRow)

data class GetLocationRequest(val locationId: Long)

data class GetLocationResponse(val location: RequireLocationRow)

data class ListLocationsResponse(val locations: List<ListLocationsRow>)

data class UpdateVehicleRequest(
    val vehicleId: String,
    val priceCents: Patch<Long> = Patch.Keep,
    val mileage: Patch<Long> = Patch.Keep,
    val featured: Patch<Boolean> = Patch.Keep,
    val notes: Patch<String?> = Patch.Keep,
)

data class UpdateVehicleResponse(val updatedCount: Long)

data class ImportMakesRequest(val makes: List<NewMake>)

data class ImportMakesResponse(val insertedCount: Long)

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

data class CancelTestDriveRequest(val testDriveId: String)

data class CancelTestDriveResponse(val deletedCount: Long)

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

class DealershipService(private val connection: Connection) {
    fun searchInventory(
        context: RpcContext,
        request: SearchInventoryRequest = SearchInventoryRequest(),
    ): SearchInventoryResponse {
        requireNonBlank(context.requestId, "requestId")
        if (request.offset < 0L) {
            throw RpcException(StatusCode.INVALID_ARGUMENT, "offset must be non-negative")
        }
        if (request.limit != null && request.limit < 0L) {
            throw RpcException(StatusCode.INVALID_ARGUMENT, "limit must be non-negative")
        }
        val filter = InventoryFilter(
            makes = request.makes,
            bodyStyles = request.bodyStyles,
            conditions = request.conditions,
            fuelTypes = request.fuelTypes,
            locationId = request.locationId,
            minYear = request.minYear,
            maxYear = request.maxYear,
            minPriceCents = request.minPriceCents,
            maxPriceCents = request.maxPriceCents,
            maxMileage = request.maxMileage,
            includeUnavailable = request.includeUnavailable,
            sort = request.sort,
            limit = request.limit,
            offset = request.offset,
        )
        return SearchInventoryResponse(InventoryClient(connection).searchInventory(filter))
    }

    fun getCatalogOverview(
        context: RpcContext,
        request: GetCatalogOverviewRequest = GetCatalogOverviewRequest(),
    ): GetCatalogOverviewResponse {
        requireNonBlank(context.requestId, "requestId")
        val overview = InventoryClient(connection).catalogOverview(request.locationId)
        return GetCatalogOverviewResponse(overview)
    }

    fun getPriceRankedInventory(
        context: RpcContext,
        request: GetPriceRankedInventoryRequest = GetPriceRankedInventoryRequest(),
    ): GetPriceRankedInventoryResponse {
        requireNonBlank(context.requestId, "requestId")
        val vehicles = InventoryClient(connection).priceRankedInventory(request.locationId)
        return GetPriceRankedInventoryResponse(vehicles)
    }

    fun getVehicle(context: RpcContext, request: GetVehicleRequest): GetVehicleResponse {
        requireNonBlank(context.requestId, "requestId")
        val vehicleId = requireNonBlank(request.vehicleId, "vehicleId")
        val vehicle = InventoryClient(connection).getVehicle(vehicleId)
            ?: throw RpcException(StatusCode.NOT_FOUND, "vehicle $vehicleId not found")
        return GetVehicleResponse(vehicle)
    }

    fun getLocation(context: RpcContext, request: GetLocationRequest): GetLocationResponse {
        requireNonBlank(context.requestId, "requestId")
        val location = try {
            ShowroomClient(connection).requireLocation(request.locationId)
        } catch (err: SQLException) {
            if (isMissingRowError(err.message)) {
                throw RpcException(StatusCode.NOT_FOUND, "location ${request.locationId} not found", err)
            }
            throw err
        }
        return GetLocationResponse(location)
    }

    fun listLocations(context: RpcContext): ListLocationsResponse {
        requireNonBlank(context.requestId, "requestId")
        return ListLocationsResponse(ShowroomClient(connection).listLocations())
    }

    fun updateVehicle(context: RpcContext, request: UpdateVehicleRequest): UpdateVehicleResponse {
        requireNonBlank(context.requestId, "requestId")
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
        return UpdateVehicleResponse(updatedCount)
    }

    fun importMakes(context: RpcContext, request: ImportMakesRequest): ImportMakesResponse {
        requireNonBlank(context.requestId, "requestId")
        if (request.makes.isEmpty()) {
            return ImportMakesResponse(0L)
        }
        for (make in request.makes) {
            requireNonBlank(make.name, "make.name")
            requireNonBlank(make.country, "make.country")
        }
        val insertedCount = InventoryClient(connection).importMakes(request.makes)
        return ImportMakesResponse(insertedCount)
    }

    fun bookTestDrive(context: RpcContext, request: BookTestDriveRequest): BookTestDriveResponse {
        requireNonBlank(context.requestId, "requestId")
        val vehicleId = requireNonBlank(request.vehicleId, "vehicleId")
        val customerName = requireNonBlank(request.customerName, "customerName")
        val customerEmail = requireNonBlank(request.customerEmail, "customerEmail")
        val scheduledFor = requireNonBlank(request.scheduledFor, "scheduledFor")
        val customerPhone = request.customerPhone?.trim()?.ifEmpty { null }

        return inTransaction {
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

    fun cancelTestDrive(context: RpcContext, request: CancelTestDriveRequest): CancelTestDriveResponse {
        requireNonBlank(context.requestId, "requestId")
        val testDriveId = requireNonBlank(request.testDriveId, "testDriveId")
        val deletedCount = ShowroomClient(connection).deleteTestDrive(testDriveId)
        if (deletedCount == 0L) {
            throw RpcException(StatusCode.NOT_FOUND, "test drive $testDriveId not found")
        }
        return CancelTestDriveResponse(deletedCount)
    }

    fun recordSale(context: RpcContext, request: RecordSaleRequest): RecordSaleResponse {
        requireNonBlank(context.requestId, "requestId")
        val vehicleId = requireNonBlank(request.vehicleId, "vehicleId")
        val buyerName = requireNonBlank(request.buyerName, "buyerName")
        val buyerEmail = requireNonBlank(request.buyerEmail, "buyerEmail")
        val buyerPhone = request.buyerPhone?.trim()?.ifEmpty { null }
        if (request.salePriceCents <= 0L) {
            throw RpcException(StatusCode.INVALID_ARGUMENT, "salePriceCents must be positive")
        }

        return inTransaction {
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

    fun getSalesDashboard(
        context: RpcContext,
        request: GetSalesDashboardRequest = GetSalesDashboardRequest(),
    ): GetSalesDashboardResponse {
        requireNonBlank(context.requestId, "requestId")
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

    private inline fun <T> inTransaction(block: () -> T): T {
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
}
