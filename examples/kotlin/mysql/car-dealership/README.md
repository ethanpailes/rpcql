# Car Dealership (Kotlin + MySQL)

Minimal HTTP web app showcasing `rpcql` with the `mysql` dialect in Kotlin (JDBC + shared JDK 22+ FFM `java/rpcqlmysql` planner).

## Prerequisites

- JDK 22+ and Kotlin 2.x (`kotlinc`)
- Build `rpcql-mysql` and the CLI tools from the repository root:

```sh
cargo build -p rpcql-mysql -p rpcql -p rpcqlc -p rpcql-gen
```

- A MySQL JDBC driver JAR (e.g. `mysql-connector-j.jar` or `mariadb-java-client.jar`).

## Regenerate clients

```sh
../../../../target/debug/rpcql gen
```

## Compile and run

```sh
javac -d out/java ../../../../java/rpcqlmysql/src/main/java/rpcqlmysql/*.java
kotlinc -jvm-target 21 -cp out/java -d out/app.jar -include-runtime \
  src/main/kotlin/rpcql/*.kt \
  src/main/kotlin/Main.kt

DATABASE_URL='jdbc:mysql://127.0.0.1:3306/car_dealership?user=root&allowMultiQueries=true' \
  java --enable-native-access=ALL-UNNAMED -cp out/java:out/app.jar:/path/to/mysql-connector-j.jar MainKt --setup
```
