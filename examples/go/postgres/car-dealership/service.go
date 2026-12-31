package main

import (
	"crypto/rand"
	"errors"
	"fmt"
	"strings"

	"example.com/car-dealership-pg/internal/rpcql/inventory"
	"example.com/car-dealership-pg/internal/rpcql/sales"
	"example.com/car-dealership-pg/internal/rpcql/showroom"
	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgxpool"
)

// DealershipService exposes car-dealership backend RPCs directly over generated rpcql clients.
type DealershipService struct {
	pool *pgxpool.Pool
}

func NewDealershipService(pool *pgxpool.Pool) *DealershipService {
	return &DealershipService{pool: pool}
}

type SearchInventoryRequest struct {
	Filter inventory.InventoryFilter
}

type SearchInventoryResponse struct {
	Vehicles []inventory.SearchInventoryRow
}

type GetCatalogOverviewRequest struct {
	LocationID *int64
}

type GetCatalogOverviewResponse struct {
	Overview inventory.CatalogOverview
}

type GetPriceRankedInventoryRequest struct {
	LocationID *int64
}

type GetPriceRankedInventoryResponse struct {
	Vehicles []inventory.PriceRankedInventoryRow
}

type GetVehicleRequest struct {
	VehicleID string
}

type GetVehicleResponse struct {
	Vehicle inventory.GetVehicleRow
}

type GetLocationRequest struct {
	LocationID int64
}

type GetLocationResponse struct {
	Location showroom.RequireLocationRow
}

type ListLocationsRequest struct{}

type ListLocationsResponse struct {
	Locations []showroom.ListLocationsRow
}

type UpdateVehicleRequest struct {
	VehicleID string
	Patch     inventory.VehiclePatch
}

type UpdateVehicleResponse struct {
	Vehicle inventory.UpdateVehicleRow
}

type ImportMakesRequest struct {
	Makes []inventory.NewMake
}

type ImportMakesResponse struct {
	InsertedCount int64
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

type CancelTestDriveRequest struct {
	TestDriveID string
}

type CancelTestDriveResponse struct {
	DeletedCount int64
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

func (service *DealershipService) SearchInventory(rpcCtx Context, req SearchInventoryRequest) (SearchInventoryResponse, error) {
	filter := req.Filter
	if filter.Sort == "" {
		filter.Sort = inventory.InventorySortFeaturedFirst
	}
	vehicles, err := inventory.NewClient(service.pool).SearchInventory(rpcCtx, filter)
	if err != nil {
		return SearchInventoryResponse{}, err
	}
	return SearchInventoryResponse{Vehicles: vehicles}, nil
}

func (service *DealershipService) GetCatalogOverview(rpcCtx Context, req GetCatalogOverviewRequest) (GetCatalogOverviewResponse, error) {
	overview, err := inventory.NewClient(service.pool).CatalogOverview(rpcCtx, req.LocationID)
	if err != nil {
		return GetCatalogOverviewResponse{}, err
	}
	return GetCatalogOverviewResponse{Overview: overview}, nil
}

func (service *DealershipService) GetPriceRankedInventory(rpcCtx Context, req GetPriceRankedInventoryRequest) (GetPriceRankedInventoryResponse, error) {
	vehicles, err := inventory.NewClient(service.pool).PriceRankedInventory(rpcCtx, req.LocationID)
	if err != nil {
		return GetPriceRankedInventoryResponse{}, err
	}
	return GetPriceRankedInventoryResponse{Vehicles: vehicles}, nil
}

func (service *DealershipService) GetVehicle(rpcCtx Context, req GetVehicleRequest) (GetVehicleResponse, error) {
	if strings.TrimSpace(req.VehicleID) == "" {
		return GetVehicleResponse{}, NewStatusError(CodeInvalidArgument, "vehicle_id is required")
	}
	vehicle, err := inventory.NewClient(service.pool).GetVehicle(rpcCtx, req.VehicleID)
	if err != nil {
		return GetVehicleResponse{}, err
	}
	if vehicle == nil {
		return GetVehicleResponse{}, NewStatusError(CodeNotFound, fmt.Sprintf("vehicle %q not found", req.VehicleID))
	}
	return GetVehicleResponse{Vehicle: *vehicle}, nil
}

func (service *DealershipService) GetLocation(rpcCtx Context, req GetLocationRequest) (GetLocationResponse, error) {
	location, err := showroom.NewClient(service.pool).RequireLocation(rpcCtx, req.LocationID)
	if err != nil {
		if errors.Is(err, pgx.ErrNoRows) || strings.Contains(err.Error(), "expected exactly 1 row, got 0") {
			return GetLocationResponse{}, NewStatusError(CodeNotFound, fmt.Sprintf("location %d not found", req.LocationID))
		}
		return GetLocationResponse{}, err
	}
	return GetLocationResponse{Location: location}, nil
}

func (service *DealershipService) ListLocations(rpcCtx Context, _ ListLocationsRequest) (ListLocationsResponse, error) {
	locations, err := showroom.NewClient(service.pool).ListLocations(rpcCtx)
	if err != nil {
		return ListLocationsResponse{}, err
	}
	return ListLocationsResponse{Locations: locations}, nil
}

func (service *DealershipService) UpdateVehicle(rpcCtx Context, req UpdateVehicleRequest) (UpdateVehicleResponse, error) {
	if strings.TrimSpace(req.VehicleID) == "" {
		return UpdateVehicleResponse{}, NewStatusError(CodeInvalidArgument, "vehicle_id is required")
	}
	patch := normalizeVehiclePatch(req.Patch)
	updatedRows, err := inventory.NewClient(service.pool).UpdateVehicle(rpcCtx, req.VehicleID, patch)
	if err != nil {
		return UpdateVehicleResponse{}, err
	}
	if len(updatedRows) == 0 {
		return UpdateVehicleResponse{}, NewStatusError(CodeNotFound, fmt.Sprintf("vehicle %q not found", req.VehicleID))
	}
	return UpdateVehicleResponse{Vehicle: updatedRows[0]}, nil
}

func (service *DealershipService) ImportMakes(rpcCtx Context, req ImportMakesRequest) (ImportMakesResponse, error) {
	makes := req.Makes
	if makes == nil {
		makes = []inventory.NewMake{}
	}
	insertedCount, err := inventory.NewClient(service.pool).ImportMakes(rpcCtx, makes)
	if err != nil {
		return ImportMakesResponse{}, err
	}
	return ImportMakesResponse{InsertedCount: insertedCount}, nil
}

func (service *DealershipService) BookTestDrive(rpcCtx Context, req BookTestDriveRequest) (BookTestDriveResponse, error) {
	if strings.TrimSpace(req.VehicleID) == "" ||
		strings.TrimSpace(req.CustomerName) == "" ||
		strings.TrimSpace(req.CustomerEmail) == "" ||
		strings.TrimSpace(req.ScheduledFor) == "" {
		return BookTestDriveResponse{}, NewStatusError(CodeInvalidArgument, "vehicle_id, customer_name, customer_email, and scheduled_for are required")
	}

	tx, err := service.pool.Begin(rpcCtx)
	if err != nil {
		return BookTestDriveResponse{}, err
	}
	defer tx.Rollback(rpcCtx)

	vehicle, err := inventory.NewClient(tx).GetVehicle(rpcCtx, req.VehicleID)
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

func (service *DealershipService) CancelTestDrive(rpcCtx Context, req CancelTestDriveRequest) (CancelTestDriveResponse, error) {
	if strings.TrimSpace(req.TestDriveID) == "" {
		return CancelTestDriveResponse{}, NewStatusError(CodeInvalidArgument, "test_drive_id is required")
	}
	deletedCount, err := showroom.NewClient(service.pool).DeleteTestDrive(rpcCtx, req.TestDriveID)
	if err != nil {
		return CancelTestDriveResponse{}, err
	}
	if deletedCount == 0 {
		return CancelTestDriveResponse{}, NewStatusError(CodeNotFound, fmt.Sprintf("test drive %q not found", req.TestDriveID))
	}
	return CancelTestDriveResponse{DeletedCount: deletedCount}, nil
}

func (service *DealershipService) RecordSale(rpcCtx Context, req RecordSaleRequest) (RecordSaleResponse, error) {
	if strings.TrimSpace(req.VehicleID) == "" ||
		strings.TrimSpace(req.BuyerName) == "" ||
		strings.TrimSpace(req.BuyerEmail) == "" ||
		req.SalePriceCents <= 0 {
		return RecordSaleResponse{}, NewStatusError(CodeInvalidArgument, "vehicle_id, buyer_name, buyer_email, and positive sale_price_cents are required")
	}

	tx, err := service.pool.Begin(rpcCtx)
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

func (service *DealershipService) GetSalesDashboard(rpcCtx Context, req GetSalesDashboardRequest) (GetSalesDashboardResponse, error) {
	sortOrder := req.Sort
	if sortOrder == "" {
		sortOrder = sales.LeaderboardSortRevenueDesc
	}
	recentLimit := req.RecentLimit
	if recentLimit <= 0 {
		recentLimit = 10
	}

	salesClient := sales.NewClient(service.pool)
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
