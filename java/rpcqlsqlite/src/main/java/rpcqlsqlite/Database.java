package rpcqlsqlite;

import java.lang.foreign.Arena;
import java.lang.foreign.FunctionDescriptor;
import java.lang.foreign.Linker;
import java.lang.foreign.MemorySegment;
import java.lang.foreign.SymbolLookup;
import java.lang.foreign.ValueLayout;
import java.lang.invoke.MethodHandle;
import java.net.URISyntaxException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.security.CodeSource;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.Objects;
import java.util.concurrent.locks.ReentrantLock;

/**
 * Thin JDK 22+ Foreign Function &amp; Memory wrapper around the generic {@code rpcql-sqlite} C API.
 * Pass {@code --enable-native-access=ALL-UNNAMED} (or your module name) when running the JVM.
 */
public final class Database implements Executor, AutoCloseable {
    private static final class NativeBindings {
        final MethodHandle open;
        final MethodHandle close;
        final MethodHandle execBatch;
        final MethodHandle moduleLoad;
        final MethodHandle moduleFree;
        final MethodHandle queryJson;
        final MethodHandle queryValueJson;
        final MethodHandle modCountJson;
        final MethodHandle modRowsJson;
        final MethodHandle stringFree;

        NativeBindings(SymbolLookup lookup) {
            Linker linker = Linker.nativeLinker();
            this.open = downcall(linker, lookup, "rpcql_sqlite_open",
                    FunctionDescriptor.of(ValueLayout.JAVA_INT, ValueLayout.ADDRESS, ValueLayout.ADDRESS, ValueLayout.ADDRESS));
            this.close = downcall(linker, lookup, "rpcql_sqlite_close",
                    FunctionDescriptor.ofVoid(ValueLayout.ADDRESS));
            this.execBatch = downcall(linker, lookup, "rpcql_sqlite_exec_batch",
                    FunctionDescriptor.of(ValueLayout.JAVA_INT, ValueLayout.ADDRESS, ValueLayout.ADDRESS, ValueLayout.ADDRESS));
            this.moduleLoad = downcall(linker, lookup, "rpcql_sqlite_module_load",
                    FunctionDescriptor.of(ValueLayout.JAVA_INT, ValueLayout.ADDRESS, ValueLayout.ADDRESS, ValueLayout.ADDRESS));
            this.moduleFree = downcall(linker, lookup, "rpcql_sqlite_module_free",
                    FunctionDescriptor.ofVoid(ValueLayout.ADDRESS));
            this.queryJson = downcall(linker, lookup, "rpcql_sqlite_query_json",
                    FunctionDescriptor.of(ValueLayout.JAVA_INT, ValueLayout.ADDRESS, ValueLayout.ADDRESS,
                            ValueLayout.ADDRESS, ValueLayout.ADDRESS, ValueLayout.ADDRESS, ValueLayout.ADDRESS));
            this.queryValueJson = downcall(linker, lookup, "rpcql_sqlite_query_value_json",
                    FunctionDescriptor.of(ValueLayout.JAVA_INT, ValueLayout.ADDRESS, ValueLayout.ADDRESS,
                            ValueLayout.ADDRESS, ValueLayout.ADDRESS, ValueLayout.ADDRESS, ValueLayout.ADDRESS));
            this.modCountJson = downcall(linker, lookup, "rpcql_sqlite_mod_count_json",
                    FunctionDescriptor.of(ValueLayout.JAVA_INT, ValueLayout.ADDRESS, ValueLayout.ADDRESS,
                            ValueLayout.ADDRESS, ValueLayout.ADDRESS, ValueLayout.ADDRESS, ValueLayout.ADDRESS));
            this.modRowsJson = downcall(linker, lookup, "rpcql_sqlite_mod_rows_json",
                    FunctionDescriptor.of(ValueLayout.JAVA_INT, ValueLayout.ADDRESS, ValueLayout.ADDRESS,
                            ValueLayout.ADDRESS, ValueLayout.ADDRESS, ValueLayout.ADDRESS, ValueLayout.ADDRESS));
            this.stringFree = downcall(linker, lookup, "rpcql_sqlite_string_free",
                    FunctionDescriptor.ofVoid(ValueLayout.ADDRESS));
        }

        private static MethodHandle downcall(Linker linker, SymbolLookup lookup, String name, FunctionDescriptor desc) {
            MemorySegment symbol = lookup.find(name)
                    .orElseThrow(() -> new RpcqlSqliteException("missing native symbol `" + name + "` in librpcql_sqlite"));
            return linker.downcallHandle(symbol, desc);
        }
    }

    private static volatile NativeBindings defaultBindings;

    private final NativeBindings nativeLib;
    private final ReentrantLock lock = new ReentrantLock();
    private final Map<String, MemorySegment> modules = new HashMap<>();
    private MemorySegment handle;

    private Database(NativeBindings nativeLib, MemorySegment handle) {
        this.nativeLib = nativeLib;
        this.handle = handle;
    }

    /** Opens a SQLite database at {@code path} (pass {@code ":memory:"} for an in-memory database). */
    public static Database open(String path) {
        return open(path, null);
    }

    /** Opens a SQLite database using an explicit path to {@code librpcql_sqlite}. */
    public static Database open(String path, Path libPath) {
        Objects.requireNonNull(path, "path");
        NativeBindings bindings = (libPath != null) ? loadBindings(libPath) : getDefaultBindings();
        try (Arena arena = Arena.ofConfined()) {
            MemorySegment cPath = arena.allocateFrom(path, StandardCharsets.UTF_8);
            MemorySegment outDb = arena.allocate(ValueLayout.ADDRESS);
            MemorySegment outErr = arena.allocate(ValueLayout.ADDRESS);
            int rc = (int) bindings.open.invokeExact(cPath, outDb, outErr);
            if (rc != 0) {
                throw new RpcqlSqliteException(takeError(bindings, outErr));
            }
            MemorySegment dbPtr = outDb.get(ValueLayout.ADDRESS, 0);
            return new Database(bindings, dbPtr);
        } catch (RpcqlSqliteException | Error err) {
            throw err;
        } catch (Throwable err) {
            throw new RpcqlSqliteException("rpcql_sqlite_open failed", err);
        }
    }

    public void execBatch(String sql) {
        Objects.requireNonNull(sql, "sql");
        lock.lock();
        try {
            MemorySegment dbPtr = requireOpen();
            try (Arena arena = Arena.ofConfined()) {
                MemorySegment cSql = arena.allocateFrom(sql, StandardCharsets.UTF_8);
                MemorySegment outErr = arena.allocate(ValueLayout.ADDRESS);
                int rc = (int) nativeLib.execBatch.invokeExact(dbPtr, cSql, outErr);
                if (rc != 0) {
                    throw new RpcqlSqliteException(takeError(nativeLib, outErr));
                }
            }
        } catch (RpcqlSqliteException | Error err) {
            throw err;
        } catch (Throwable err) {
            throw new RpcqlSqliteException("rpcql_sqlite_exec_batch failed", err);
        } finally {
            lock.unlock();
        }
    }

    public Transaction beginImmediate() {
        execBatch("BEGIN IMMEDIATE;");
        return new Transaction(this);
    }

    @Override
    public String queryJson(String moduleJson, String query, String argsJson) {
        return invokeRows(nativeLib.queryJson, moduleJson, query, argsJson);
    }

    @Override
    public String queryValueJson(String moduleJson, String query, String argsJson) {
        return invokeRows(nativeLib.queryValueJson, moduleJson, query, argsJson);
    }

    @Override
    public String modRowsJson(String moduleJson, String modify, String argsJson) {
        return invokeRows(nativeLib.modRowsJson, moduleJson, modify, argsJson);
    }

    @Override
    public long modCountJson(String moduleJson, String modify, String argsJson) {
        Objects.requireNonNull(moduleJson, "moduleJson");
        Objects.requireNonNull(modify, "modify");
        Objects.requireNonNull(argsJson, "argsJson");
        lock.lock();
        try {
            MemorySegment dbPtr = requireOpen();
            MemorySegment modPtr = loadModuleLocked(moduleJson);
            try (Arena arena = Arena.ofConfined()) {
                MemorySegment cName = arena.allocateFrom(modify, StandardCharsets.UTF_8);
                MemorySegment cArgs = arena.allocateFrom(argsJson, StandardCharsets.UTF_8);
                MemorySegment outCount = arena.allocate(ValueLayout.JAVA_LONG);
                MemorySegment outErr = arena.allocate(ValueLayout.ADDRESS);
                int rc = (int) nativeLib.modCountJson.invokeExact(dbPtr, modPtr, cName, cArgs, outCount, outErr);
                if (rc != 0) {
                    throw new RpcqlSqliteException(takeError(nativeLib, outErr));
                }
                return outCount.get(ValueLayout.JAVA_LONG, 0);
            }
        } catch (RpcqlSqliteException | Error err) {
            throw err;
        } catch (Throwable err) {
            throw new RpcqlSqliteException("rpcql_sqlite_mod_count_json failed", err);
        } finally {
            lock.unlock();
        }
    }

    @Override
    public void close() {
        lock.lock();
        try {
            if (handle == null) {
                return;
            }
            for (MemorySegment modPtr : modules.values()) {
                try {
                    nativeLib.moduleFree.invokeExact(modPtr);
                } catch (Throwable ignored) {
                }
            }
            modules.clear();
            try {
                nativeLib.close.invokeExact(handle);
            } catch (Throwable ignored) {
            }
            handle = null;
        } finally {
            lock.unlock();
        }
    }

    private String invokeRows(MethodHandle fn, String moduleJson, String name, String argsJson) {
        Objects.requireNonNull(moduleJson, "moduleJson");
        Objects.requireNonNull(name, "name");
        Objects.requireNonNull(argsJson, "argsJson");
        lock.lock();
        try {
            MemorySegment dbPtr = requireOpen();
            MemorySegment modPtr = loadModuleLocked(moduleJson);
            try (Arena arena = Arena.ofConfined()) {
                MemorySegment cName = arena.allocateFrom(name, StandardCharsets.UTF_8);
                MemorySegment cArgs = arena.allocateFrom(argsJson, StandardCharsets.UTF_8);
                MemorySegment outRows = arena.allocate(ValueLayout.ADDRESS);
                MemorySegment outErr = arena.allocate(ValueLayout.ADDRESS);
                int rc = (int) fn.invokeExact(dbPtr, modPtr, cName, cArgs, outRows, outErr);
                if (rc != 0) {
                    freeCString(nativeLib, outRows.get(ValueLayout.ADDRESS, 0));
                    throw new RpcqlSqliteException(takeError(nativeLib, outErr));
                }
                return takeCString(nativeLib, outRows.get(ValueLayout.ADDRESS, 0));
            }
        } catch (RpcqlSqliteException | Error err) {
            throw err;
        } catch (Throwable err) {
            throw new RpcqlSqliteException("rpcql_sqlite query call failed", err);
        } finally {
            lock.unlock();
        }
    }

    private MemorySegment requireOpen() {
        if (handle == null) {
            throw new RpcqlSqliteException("rpcqlsqlite: database is closed");
        }
        return handle;
    }

    private MemorySegment loadModuleLocked(String moduleJson) throws Throwable {
        MemorySegment cached = modules.get(moduleJson);
        if (cached != null) {
            return cached;
        }
        try (Arena arena = Arena.ofConfined()) {
            MemorySegment cJson = arena.allocateFrom(moduleJson, StandardCharsets.UTF_8);
            MemorySegment outMod = arena.allocate(ValueLayout.ADDRESS);
            MemorySegment outErr = arena.allocate(ValueLayout.ADDRESS);
            int rc = (int) nativeLib.moduleLoad.invokeExact(cJson, outMod, outErr);
            if (rc != 0) {
                throw new RpcqlSqliteException(takeError(nativeLib, outErr));
            }
            MemorySegment modPtr = outMod.get(ValueLayout.ADDRESS, 0);
            modules.put(moduleJson, modPtr);
            return modPtr;
        }
    }

    private static String takeError(NativeBindings lib, MemorySegment outErrSlot) {
        String msg = takeCString(lib, outErrSlot.get(ValueLayout.ADDRESS, 0));
        return msg.isEmpty() ? "rpcqlsqlite: unknown error" : msg;
    }

    private static String takeCString(NativeBindings lib, MemorySegment ptr) {
        if (ptr == null || ptr.equals(MemorySegment.NULL)) {
            return "";
        }
        try {
            return ptr.reinterpret(Long.MAX_VALUE).getString(0, StandardCharsets.UTF_8);
        } finally {
            freeCString(lib, ptr);
        }
    }

    private static void freeCString(NativeBindings lib, MemorySegment ptr) {
        if (ptr == null || ptr.equals(MemorySegment.NULL)) {
            return;
        }
        try {
            lib.stringFree.invokeExact(ptr);
        } catch (Throwable ignored) {
        }
    }

    private static NativeBindings getDefaultBindings() {
        NativeBindings existing = defaultBindings;
        if (existing != null) {
            return existing;
        }
        synchronized (Database.class) {
            if (defaultBindings == null) {
                defaultBindings = loadBindings(null);
            }
            return defaultBindings;
        }
    }

    private static NativeBindings loadBindings(Path explicitPath) {
        List<String> tried = new ArrayList<>();
        IllegalArgumentException lastError = null;

        if (explicitPath != null) {
            tried.add(explicitPath.toString());
            try {
                return new NativeBindings(SymbolLookup.libraryLookup(explicitPath, Arena.global()));
            } catch (IllegalArgumentException err) {
                lastError = err;
            }
        } else {
            String envPath = System.getenv("RPCQL_SQLITE_LIB");
            if (envPath != null && !envPath.isEmpty()) {
                tried.add(envPath);
                try {
                    return new NativeBindings(SymbolLookup.libraryLookup(Path.of(envPath), Arena.global()));
                } catch (IllegalArgumentException err) {
                    lastError = err;
                }
            } else {
                List<String> libNames = defaultLibraryNames();
                for (Path root : candidateSearchRoots()) {
                    for (Path cursor = root; cursor != null; cursor = cursor.getParent()) {
                        for (String profile : List.of("debug", "release")) {
                            Path targetDir = cursor.resolve("target").resolve(profile);
                            if (!Files.isDirectory(targetDir)) {
                                continue;
                            }
                            for (String name : libNames) {
                                Path candidate = targetDir.resolve(name);
                                if (Files.isRegularFile(candidate)) {
                                    tried.add(candidate.toString());
                                    try {
                                        return new NativeBindings(SymbolLookup.libraryLookup(candidate, Arena.global()));
                                    } catch (IllegalArgumentException err) {
                                        lastError = err;
                                    }
                                }
                            }
                        }
                    }
                }
                for (String name : libNames) {
                    tried.add(name);
                    try {
                        return new NativeBindings(SymbolLookup.libraryLookup(name, Arena.global()));
                    } catch (IllegalArgumentException err) {
                        lastError = err;
                    }
                }
            }
        }

        throw new RpcqlSqliteException(
                "failed to load librpcql_sqlite (tried: " + String.join(", ", tried)
                        + "; build with `cargo build -p rpcql-sqlite` or set RPCQL_SQLITE_LIB)",
                lastError);
    }

    private static List<String> defaultLibraryNames() {
        String os = System.getProperty("os.name", "").toLowerCase(Locale.ROOT);
        if (os.contains("mac")) {
            return List.of("librpcql_sqlite.dylib");
        }
        if (os.contains("win")) {
            return List.of("rpcql_sqlite.dll", "librpcql_sqlite.dll");
        }
        return List.of("librpcql_sqlite.so");
    }

    private static List<Path> candidateSearchRoots() {
        List<Path> roots = new ArrayList<>();
        CodeSource source = Database.class.getProtectionDomain().getCodeSource();
        if (source != null && source.getLocation() != null) {
            try {
                Path loc = Path.of(source.getLocation().toURI()).toAbsolutePath();
                roots.add(Files.isDirectory(loc) ? loc : loc.getParent());
            } catch (URISyntaxException | IllegalArgumentException ignored) {
            }
        }
        roots.add(Path.of("").toAbsolutePath());
        return roots;
    }
}
