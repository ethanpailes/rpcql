# Car Dealership (Go + MySQL)

Minimal HTTP web app showcasing `rpcql` with the `mysql` dialect in Go (`database/sql` + `go/rpcqlmysql` cgo planner).

## Prerequisites

Build `rpcql-mysql` and the CLI tools from the repository root:

```sh
cargo build -p rpcql-mysql -p rpcql -p rpcqlc -p rpcql-gen
```

Fetch the MySQL driver (for running against a live server):

```sh
go get github.com/go-sql-driver/mysql
```

## Regenerate clients

```sh
../../../../target/debug/rpcql gen
```

## Run

Create an empty MySQL/MariaDB database (e.g. `car_dealership`), then:

```sh
DATABASE_URL='root@tcp(127.0.0.1:3306)/car_dealership?multiStatements=true' go run . --setup
```

To compile without `github.com/go-sql-driver/mysql` (e.g. offline):

```sh
go build -tags no_mysql_driver .
```
