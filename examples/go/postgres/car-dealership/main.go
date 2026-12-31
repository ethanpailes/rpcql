package main

import (
	"context"
	"crypto/rand"
	_ "embed"
	"errors"
	"fmt"
	"log"
	"os"
	"slices"
	"strings"

	"example.com/car-dealership-pg/internal/rpcql/inventory"
	"example.com/car-dealership-pg/internal/rpcql/sales"
	"example.com/car-dealership-pg/internal/rpcql/showroom"
	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgxpool"
)

//go:embed schema.sql
var schemaSQL string

//go:embed seed.sql
var seedSQL string

//go:embed rpcql/sql/queries.sql
var queriesSQL string

type UpdateVehicleRequest struct {
	VehicleID string
	Patch     inventory.VehiclePatch
}

type BookTestDriveRequest struct {
	VehicleID     string
	CustomerName  string
	CustomerEmail string
	CustomerPhone *string
	SalespersonID *int64
	ScheduledFor  string
}

type BookTestDriveResponse struct {
	TestDriveID string
	CustomerID  string
}

type RecordSaleRequest struct {
	VehicleID      string
	BuyerName      string
	BuyerEmail     string
	BuyerPhone     *string
	SalespersonID  int64
	SalePriceCents int64
}

type RecordSaleResponse struct {
	SaleID              string
	CustomerID          string
	CancelledTestDrives int64
}

type GetSalesDashboardRequest struct {
	LocationID  *int64
	ActiveOnly  bool
	Sort        sales.LeaderboardSort
	RecentLimit int64
}

type GetSalesDashboardResponse struct {
	Leaderboard []sales.SalespersonLeaderboardRow
	RecentSales []sales.RecentSalesRow
}

func ptr[Value any](value Value) *Value {
	return &value
}

func formatDollars(cents int64) string {
	remainder := cents % 100
	if remainder < 0 {
		remainder = -remainder
	}
	return fmt.Sprintf("$%d.%02d", cents/100, remainder)
}

func formatOptDollars(cents *int64) string {
	if cents == nil {
		return "none"
	}
	return formatDollars(*cents)
}

func normalizeVehiclePatch(patch inventory.VehiclePatch) inventory.VehiclePatch {
	if patch.PriceCents == nil {
		patch.PriceCents = inventory.PatchKeep[int64]{}
	}
	if patch.Mileage == nil {
		patch.Mileage = inventory.PatchKeep[int64]{}
	}
	if patch.Featured == nil {
		patch.Featured = inventory.PatchKeep[bool]{}
	}
	if patch.Notes == nil {
		patch.Notes = inventory.PatchKeep[*string]{}
	}
	return patch
}

func newUUID() string {
	var raw [16]byte
	_, _ = rand.Read(raw[:])
	raw[6] = (raw[6] & 0x0f) | 0x40
	raw[8] = (raw[8] & 0x3f) | 0x80
	return fmt.Sprintf("%08x-%04x-%04x-%04x-%012x", raw[0:4], raw[4:6], raw[6:8], raw[8:10], raw[10:16])
}

func handleSearchInventory(rpcCtx Context, pool *pgxpool.Pool, filter inventory.InventoryFilter) ([]inventory.SearchInventoryRow, error) {
	if filter.Sort == "" {
		filter.Sort = inventory.InventorySortFeaturedFirst
	}
	return inventory.NewClient(pool).SearchInventory(rpcCtx, filter)
}

func handleGetCatalogOverview(rpcCtx Context, pool *pgxpool.Pool, locationID *int64) (inventory.CatalogOverview, error) {
	return inventory.NewClient(pool).CatalogOverview(rpcCtx, locationID)
}

func handleGetPriceRankedInventory(rpcCtx Context, pool *pgxpool.Pool, locationID *int64) ([]inventory.PriceRankedInventoryRow, error) {
	return inventory.NewClient(pool).PriceRankedInventory(rpcCtx, locationID)
}

func handleGetVehicle(rpcCtx Context, pool *pgxpool.Pool, vehicleID string) (inventory.GetVehicleRow, error) {
	if strings.TrimSpace(vehicleID) == "" {
		return inventory.GetVehicleRow{}, NewStatusError(CodeInvalidArgument, "vehicle_id is required")
	}
	vehicle, err := inventory.NewClient(pool).GetVehicle(rpcCtx, vehicleID)
	if err != nil {
		return inventory.GetVehicleRow{}, err
	}
	if vehicle == nil {
		return inventory.GetVehicleRow{}, NewStatusError(CodeNotFound, fmt.Sprintf("vehicle %q not found", vehicleID))
	}
	return *vehicle, nil
}

func handleGetLocation(rpcCtx Context, pool *pgxpool.Pool, locationID int64) (showroom.RequireLocationRow, error) {
	location, err := showroom.NewClient(pool).RequireLocation(rpcCtx, locationID)
	if err != nil {
		if errors.Is(err, pgx.ErrNoRows) || strings.Contains(err.Error(), "expected exactly 1 row, got 0") {
			return showroom.RequireLocationRow{}, NewStatusError(CodeNotFound, fmt.Sprintf("location %d not found", locationID))
		}
		return showroom.RequireLocationRow{}, err
	}
	return location, nil
}

func handleListLocations(rpcCtx Context, pool *pgxpool.Pool, _ struct{}) ([]showroom.ListLocationsRow, error) {
	return showroom.NewClient(pool).ListLocations(rpcCtx)
}

func handleUpdateVehicle(rpcCtx Context, pool *pgxpool.Pool, req UpdateVehicleRequest) (inventory.UpdateVehicleRow, error) {
	if strings.TrimSpace(req.VehicleID) == "" {
		return inventory.UpdateVehicleRow{}, NewStatusError(CodeInvalidArgument, "vehicle_id is required")
	}
	updatedRows, err := inventory.NewClient(pool).UpdateVehicle(rpcCtx, req.VehicleID, normalizeVehiclePatch(req.Patch))
	if err != nil {
		return inventory.UpdateVehicleRow{}, err
	}
	if len(updatedRows) == 0 {
		return inventory.UpdateVehicleRow{}, NewStatusError(CodeNotFound, fmt.Sprintf("vehicle %q not found", req.VehicleID))
	}
	return updatedRows[0], nil
}

func handleImportMakes(rpcCtx Context, pool *pgxpool.Pool, makes []inventory.NewMake) (int64, error) {
	if makes == nil {
		makes = []inventory.NewMake{}
	}
	return inventory.NewClient(pool).ImportMakes(rpcCtx, makes)
}

func handleBookTestDrive(rpcCtx Context, pool *pgxpool.Pool, req BookTestDriveRequest) (BookTestDriveResponse, error) {
	if strings.TrimSpace(req.VehicleID) == "" ||
		strings.TrimSpace(req.CustomerName) == "" ||
		strings.TrimSpace(req.CustomerEmail) == "" ||
		strings.TrimSpace(req.ScheduledFor) == "" {
		return BookTestDriveResponse{}, NewStatusError(CodeInvalidArgument, "vehicle_id, customer_name, customer_email, and scheduled_for are required")
	}

	tx, err := pool.Begin(rpcCtx)
	if err != nil {
		return BookTestDriveResponse{}, err
	}
	defer tx.Rollback(rpcCtx)

	vehicle, err := inventory.NewClient(tx).LockVehicleStatus(rpcCtx, req.VehicleID)
	if err != nil {
		return BookTestDriveResponse{}, err
	}
	if vehicle == nil {
		return BookTestDriveResponse{}, NewStatusError(CodeNotFound, fmt.Sprintf("vehicle %q not found", req.VehicleID))
	}
	if vehicle.Status != "available" {
		return BookTestDriveResponse{}, NewStatusError(CodeFailedPrecondition, fmt.Sprintf("vehicle %q is not available", req.VehicleID))
	}

	showroomClient := showroom.NewClient(tx)
	customers, err := showroomClient.UpsertCustomer(rpcCtx, newUUID(), req.CustomerName, req.CustomerEmail, req.CustomerPhone)
	if err != nil {
		return BookTestDriveResponse{}, err
	}
	if len(customers) == 0 {
		return BookTestDriveResponse{}, NewStatusError(CodeInternal, "customer not returned after upsert")
	}
	customerID := customers[0].Id
	testDriveID := newUUID()
	if _, err := showroomClient.InsertTestDrive(rpcCtx, testDriveID, req.VehicleID, customerID, req.SalespersonID, req.ScheduledFor); err != nil {
		return BookTestDriveResponse{}, err
	}
	if err := tx.Commit(rpcCtx); err != nil {
		return BookTestDriveResponse{}, err
	}
	return BookTestDriveResponse{TestDriveID: testDriveID, CustomerID: customerID}, nil
}

func handleCancelTestDrive(rpcCtx Context, pool *pgxpool.Pool, testDriveID string) (int64, error) {
	if strings.TrimSpace(testDriveID) == "" {
		return 0, NewStatusError(CodeInvalidArgument, "test_drive_id is required")
	}
	deletedCount, err := showroom.NewClient(pool).DeleteTestDrive(rpcCtx, testDriveID)
	if err != nil {
		return 0, err
	}
	if deletedCount == 0 {
		return 0, NewStatusError(CodeNotFound, fmt.Sprintf("test drive %q not found", testDriveID))
	}
	return deletedCount, nil
}

func handleRecordSale(rpcCtx Context, pool *pgxpool.Pool, req RecordSaleRequest) (RecordSaleResponse, error) {
	if strings.TrimSpace(req.VehicleID) == "" ||
		strings.TrimSpace(req.BuyerName) == "" ||
		strings.TrimSpace(req.BuyerEmail) == "" ||
		req.SalePriceCents <= 0 {
		return RecordSaleResponse{}, NewStatusError(CodeInvalidArgument, "vehicle_id, buyer_name, buyer_email, and positive sale_price_cents are required")
	}

	tx, err := pool.Begin(rpcCtx)
	if err != nil {
		return RecordSaleResponse{}, err
	}
	defer tx.Rollback(rpcCtx)

	updatedCount, err := inventory.NewClient(tx).MarkVehicleSold(rpcCtx, req.VehicleID)
	if err != nil {
		return RecordSaleResponse{}, err
	}
	if updatedCount == 0 {
		return RecordSaleResponse{}, NewStatusError(CodeFailedPrecondition, fmt.Sprintf("vehicle %q is not available for sale", req.VehicleID))
	}

	showroomClient := showroom.NewClient(tx)
	cancelledCount, err := showroomClient.CancelScheduledTestDrives(rpcCtx, req.VehicleID)
	if err != nil {
		return RecordSaleResponse{}, err
	}
	customers, err := showroomClient.UpsertCustomer(rpcCtx, newUUID(), req.BuyerName, req.BuyerEmail, req.BuyerPhone)
	if err != nil {
		return RecordSaleResponse{}, err
	}
	if len(customers) == 0 {
		return RecordSaleResponse{}, NewStatusError(CodeInternal, "customer not returned after upsert")
	}
	customerID := customers[0].Id

	saleID := newUUID()
	recordedRows, err := sales.NewClient(tx).RecordSale(rpcCtx, saleID, req.VehicleID, customerID, req.SalespersonID, req.SalePriceCents)
	if err != nil {
		return RecordSaleResponse{}, err
	}
	if len(recordedRows) > 0 {
		saleID = recordedRows[0].Id
	}
	if err := tx.Commit(rpcCtx); err != nil {
		return RecordSaleResponse{}, err
	}
	return RecordSaleResponse{
		SaleID:              saleID,
		CustomerID:          customerID,
		CancelledTestDrives: cancelledCount,
	}, nil
}

func handleGetSalesDashboard(rpcCtx Context, pool *pgxpool.Pool, req GetSalesDashboardRequest) (GetSalesDashboardResponse, error) {
	sortOrder := req.Sort
	if sortOrder == "" {
		sortOrder = sales.LeaderboardSortRevenueDesc
	}
	recentLimit := req.RecentLimit
	if recentLimit <= 0 {
		recentLimit = 10
	}

	salesClient := sales.NewClient(pool)
	leaderboard, err := salesClient.SalespersonLeaderboard(rpcCtx, req.LocationID, req.ActiveOnly, sortOrder)
	if err != nil {
		return GetSalesDashboardResponse{}, err
	}
	recentSales, err := salesClient.RecentSales(rpcCtx, recentLimit)
	if err != nil {
		return GetSalesDashboardResponse{}, err
	}
	return GetSalesDashboardResponse{
		Leaderboard: leaderboard,
		RecentSales: recentSales,
	}, nil
}

func main() {
	ctx := context.Background()
	setup := slices.Contains(os.Args[1:], "--setup")
	databaseURL := os.Getenv("DATABASE_URL")
	if databaseURL == "" {
		databaseURL = "postgres://postgres@127.0.0.1:5432/car_dealership"
	}

	pool, err := pgxpool.New(ctx, databaseURL)
	if err != nil {
		log.Fatal(err)
	}
	defer pool.Close()

	if setup {
		for _, script := range []string{
			"CREATE EXTENSION IF NOT EXISTS rpcql_pg_ext;",
			schemaSQL,
			seedSQL,
		} {
			if _, err := pool.Exec(ctx, script); err != nil {
				log.Fatal(err)
			}
		}
	}
	if _, err := pool.Exec(ctx, queriesSQL); err != nil {
		log.Fatal(err)
	}

	server := NewServer(pool)
	Handle(server, "SearchInventory", handleSearchInventory)
	Handle(server, "GetCatalogOverview", handleGetCatalogOverview)
	Handle(server, "GetPriceRankedInventory", handleGetPriceRankedInventory)
	Handle(server, "GetVehicle", handleGetVehicle)
	Handle(server, "GetLocation", handleGetLocation)
	Handle(server, "ListLocations", handleListLocations)
	Handle(server, "UpdateVehicle", handleUpdateVehicle)
	Handle(server, "ImportMakes", handleImportMakes)
	Handle(server, "BookTestDrive", handleBookTestDrive)
	Handle(server, "CancelTestDrive", handleCancelTestDrive)
	Handle(server, "RecordSale", handleRecordSale)
	Handle(server, "GetSalesDashboard", handleGetSalesDashboard)

	runDemo(ctx, server)
}

func runDemo(baseCtx context.Context, server *Server[*pgxpool.Pool]) {
	requestSeq := 0
	nextCtx := func() Context {
		requestSeq++
		return NewRPCContext(baseCtx, fmt.Sprintf("req-%02d", requestSeq))
	}

	// Search available inventory ordered by ascending price.
	searchCtx := nextCtx()
	vehicles, searchCode, err := Call[[]inventory.SearchInventoryRow](
		server, searchCtx, "SearchInventory", inventory.InventoryFilter{Sort: inventory.InventorySortPriceAsc},
	)
	if err != nil {
		log.Fatalf("[%s] SearchInventory -> %s: %v", searchCtx.RequestID, searchCode, err)
	}
	fmt.Printf("[%s] SearchInventory -> %s (%d available vehicles)\n", searchCtx.RequestID, searchCode, len(vehicles))

	// Fetch composite catalog overview with make/body-style counts and featured pick.
	overviewCtx := nextCtx()
	overview, overviewCode, err := Call[inventory.CatalogOverview](
		server, overviewCtx, "GetCatalogOverview", (*int64)(nil),
	)
	if err != nil {
		log.Fatalf("[%s] GetCatalogOverview -> %s: %v", overviewCtx.RequestID, overviewCode, err)
	}
	featuredSummary := "none"
	if pick := overview.FeaturedPick; pick != nil {
		featuredSummary = fmt.Sprintf("%d %s %s (%s)", pick.Year, pick.Make, pick.Model, formatDollars(pick.PriceCents))
	}
	fmt.Printf("[%s] GetCatalogOverview -> %s (%d makes, %d body styles, featured=%s)\n",
		overviewCtx.RequestID, overviewCode, len(overview.Makes), len(overview.BodyStyles), featuredSummary)

	// Fetch price-ranked inventory using chained window functions.
	rankedCtx := nextCtx()
	rankedVehicles, rankedCode, err := Call[[]inventory.PriceRankedInventoryRow](
		server, rankedCtx, "GetPriceRankedInventory", (*int64)(nil),
	)
	if err != nil {
		log.Fatalf("[%s] GetPriceRankedInventory -> %s: %v", rankedCtx.RequestID, rankedCode, err)
	}
	fmt.Printf("[%s] GetPriceRankedInventory -> %s (%d rows)\n", rankedCtx.RequestID, rankedCode, len(rankedVehicles))
	for _, row := range rankedVehicles {
		fmt.Printf("    %s #%d: %d %s %s (prev=%s, running=%s)\n",
			row.Make, row.RankInMake, row.Year, row.Model, formatDollars(row.PriceCents),
			formatOptDollars(row.PrevPriceCents), formatOptDollars(row.RunningMakeTotalCents))
	}

	// Look up an existing vehicle and a missing vehicle.
	vehicleHitCtx := nextCtx()
	vehicle, vehicleHitCode, err := Call[inventory.GetVehicleRow](
		server, vehicleHitCtx, "GetVehicle", "00000000-0000-4000-8000-000000000101",
	)
	if err != nil {
		log.Fatalf("[%s] GetVehicle -> %s: %v", vehicleHitCtx.RequestID, vehicleHitCode, err)
	}
	fmt.Printf("[%s] GetVehicle(hit) -> %s (%d %s %s, %s, %s)\n",
		vehicleHitCtx.RequestID, vehicleHitCode, vehicle.Year,
		vehicle.Make, vehicle.Model,
		formatDollars(vehicle.PriceCents), vehicle.LocationName)

	vehicleMissCtx := nextCtx()
	_, vehicleMissCode, vehicleMissErr := Call[inventory.GetVehicleRow](
		server, vehicleMissCtx, "GetVehicle", "00000000-0000-4000-8000-000000000999",
	)
	if vehicleMissCode != CodeNotFound {
		log.Fatalf("[%s] GetVehicle(miss) expected %s, got %s: %v", vehicleMissCtx.RequestID, CodeNotFound, vehicleMissCode, vehicleMissErr)
	}
	fmt.Printf("[%s] GetVehicle(miss) -> %s (%v)\n", vehicleMissCtx.RequestID, vehicleMissCode, vehicleMissErr)

	// Look up an existing location and a missing location.
	locHitCtx := nextCtx()
	location, locHitCode, err := Call[showroom.RequireLocationRow](
		server, locHitCtx, "GetLocation", int64(1),
	)
	if err != nil {
		log.Fatalf("[%s] GetLocation -> %s: %v", locHitCtx.RequestID, locHitCode, err)
	}
	fmt.Printf("[%s] GetLocation(hit) -> %s (%s, %s, %s)\n",
		locHitCtx.RequestID, locHitCode, location.Name, location.City, location.State)

	locMissCtx := nextCtx()
	_, locMissCode, locMissErr := Call[showroom.RequireLocationRow](
		server, locMissCtx, "GetLocation", int64(999),
	)
	if locMissCode != CodeNotFound {
		log.Fatalf("[%s] GetLocation(miss) expected %s, got %s: %v", locMissCtx.RequestID, CodeNotFound, locMissCode, locMissErr)
	}
	fmt.Printf("[%s] GetLocation(miss) -> %s (%v)\n", locMissCtx.RequestID, locMissCode, locMissErr)

	// List all dealership locations with available vehicle counts.
	listLocCtx := nextCtx()
	locations, listLocCode, err := Call[[]showroom.ListLocationsRow](
		server, listLocCtx, "ListLocations", struct{}{},
	)
	if err != nil {
		log.Fatalf("[%s] ListLocations -> %s: %v", listLocCtx.RequestID, listLocCode, err)
	}
	fmt.Printf("[%s] ListLocations -> %s (%d locations)\n", listLocCtx.RequestID, listLocCode, len(locations))

	// Partially update a vehicle using Patch.
	updateCtx := nextCtx()
	updatedVehicle, updateCode, err := Call[inventory.UpdateVehicleRow](
		server, updateCtx, "UpdateVehicle", UpdateVehicleRequest{
			VehicleID: "00000000-0000-4000-8000-000000000101",
			Patch: inventory.VehiclePatch{
				PriceCents: inventory.PatchSet[int64]{Value: 3090000},
				Notes:      inventory.PatchSet[*string]{Value: ptr("Manager special with winter tires.")},
			},
		},
	)
	if err != nil {
		log.Fatalf("[%s] UpdateVehicle -> %s: %v", updateCtx.RequestID, updateCode, err)
	}
	fmt.Printf("[%s] UpdateVehicle -> %s (id=%s, price=%s)\n",
		updateCtx.RequestID, updateCode, updatedVehicle.Id, formatDollars(updatedVehicle.PriceCents))

	// Bulk-import makes with conflict handling (Toyota already exists).
	importCtx := nextCtx()
	insertedCount, importCode, err := Call[int64](
		server, importCtx, "ImportMakes", []inventory.NewMake{
			{Id: 100, Name: "Lucid", Country: "USA"},
			{Id: 101, Name: "Toyota", Country: "Japan"},
		},
	)
	if err != nil {
		log.Fatalf("[%s] ImportMakes -> %s: %v", importCtx.RequestID, importCode, err)
	}
	fmt.Printf("[%s] ImportMakes -> %s (inserted=%d)\n", importCtx.RequestID, importCode, insertedCount)

	// Book a test drive transactionally, then cancel it.
	bookCtx := nextCtx()
	bookResp, bookCode, err := Call[BookTestDriveResponse](
		server, bookCtx, "BookTestDrive", BookTestDriveRequest{
			VehicleID:     "00000000-0000-4000-8000-000000000102",
			CustomerName:  "Casey Morgan",
			CustomerEmail: "casey@example.com",
			CustomerPhone: ptr("503-555-0177"),
			ScheduledFor:  "2026-03-10T16:00:00Z",
		},
	)
	if err != nil {
		log.Fatalf("[%s] BookTestDrive -> %s: %v", bookCtx.RequestID, bookCode, err)
	}
	fmt.Printf("[%s] BookTestDrive -> %s (test_drive=%s, customer=%s)\n",
		bookCtx.RequestID, bookCode, bookResp.TestDriveID, bookResp.CustomerID)

	cancelCtx := nextCtx()
	deletedCount, cancelCode, err := Call[int64](
		server, cancelCtx, "CancelTestDrive", bookResp.TestDriveID,
	)
	if err != nil {
		log.Fatalf("[%s] CancelTestDrive -> %s: %v", cancelCtx.RequestID, cancelCode, err)
	}
	fmt.Printf("[%s] CancelTestDrive -> %s (deleted=%d)\n", cancelCtx.RequestID, cancelCode, deletedCount)

	// Record a sale transactionally, cancelling the seeded test drive on the Rivian R1S.
	saleCtx := nextCtx()
	saleResp, saleCode, err := Call[RecordSaleResponse](
		server, saleCtx, "RecordSale", RecordSaleRequest{
			VehicleID:      "00000000-0000-4000-8000-000000000105",
			BuyerName:      "Jordan Taylor",
			BuyerEmail:     "jordan@example.com",
			SalespersonID:  1,
			SalePriceCents: 7850000,
		},
	)
	if err != nil {
		log.Fatalf("[%s] RecordSale -> %s: %v", saleCtx.RequestID, saleCode, err)
	}
	fmt.Printf("[%s] RecordSale -> %s (sale=%s, cancelled_drives=%d)\n",
		saleCtx.RequestID, saleCode, saleResp.SaleID, saleResp.CancelledTestDrives)

	// Fetch the sales dashboard backed by inline `schema::` references.
	dashCtx := nextCtx()
	dashResp, dashCode, err := Call[GetSalesDashboardResponse](
		server, dashCtx, "GetSalesDashboard", GetSalesDashboardRequest{
			ActiveOnly:  true,
			Sort:        sales.LeaderboardSortRevenueDesc,
			RecentLimit: 5,
		},
	)
	if err != nil {
		log.Fatalf("[%s] GetSalesDashboard -> %s: %v", dashCtx.RequestID, dashCode, err)
	}
	topSeller := "none"
	if len(dashResp.Leaderboard) > 0 {
		leader := dashResp.Leaderboard[0]
		topSeller = fmt.Sprintf("%s (%d deals, %s)", leader.FullName, leader.DealsClosed, formatOptDollars(leader.TotalRevenueCents))
	}
	fmt.Printf("[%s] GetSalesDashboard -> %s (top=%s, recent_sales=%d)\n",
		dashCtx.RequestID, dashCode, topSeller, len(dashResp.RecentSales))
}
