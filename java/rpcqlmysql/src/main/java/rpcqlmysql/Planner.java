package rpcqlmysql;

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
import java.util.Base64;
import java.util.HashMap;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.Objects;
import java.util.concurrent.locks.ReentrantLock;

/**
 * Thin JDK 22+ Foreign Function &amp; Memory wrapper around the plan-only {@code rpcql-mysql} C API.
 * Pass {@code --enable-native-access=ALL-UNNAMED} when running the JVM.
 */
public final class Planner {
    private static final class NativeBindings {
        final MethodHandle moduleLoad;
        final MethodHandle planQueryJson;
        final MethodHandle planQueryValueJson;
        final MethodHandle planModJson;
        final MethodHandle verifySchemaJson;
        final MethodHandle introspectSql;
        final MethodHandle stringFree;

        NativeBindings(SymbolLookup lookup) {
            Linker linker = Linker.nativeLinker();
            this.moduleLoad = downcall(linker, lookup, "rpcql_mysql_module_load",
                    FunctionDescriptor.of(ValueLayout.JAVA_INT, ValueLayout.ADDRESS, ValueLayout.ADDRESS, ValueLayout.ADDRESS));
            this.planQueryJson = downcall(linker, lookup, "rpcql_mysql_plan_query_json",
                    FunctionDescriptor.of(ValueLayout.JAVA_INT, ValueLayout.ADDRESS, ValueLayout.ADDRESS,
                            ValueLayout.ADDRESS, ValueLayout.ADDRESS, ValueLayout.ADDRESS));
            this.planQueryValueJson = downcall(linker, lookup, "rpcql_mysql_plan_query_value_json",
                    FunctionDescriptor.of(ValueLayout.JAVA_INT, ValueLayout.ADDRESS, ValueLayout.ADDRESS,
                            ValueLayout.ADDRESS, ValueLayout.ADDRESS, ValueLayout.ADDRESS));
            this.planModJson = downcall(linker, lookup, "rpcql_mysql_plan_mod_json",
                    FunctionDescriptor.of(ValueLayout.JAVA_INT, ValueLayout.ADDRESS, ValueLayout.ADDRESS,
                            ValueLayout.ADDRESS, ValueLayout.ADDRESS, ValueLayout.ADDRESS));
            this.verifySchemaJson = downcall(linker, lookup, "rpcql_mysql_verify_schema_json",
                    FunctionDescriptor.of(ValueLayout.JAVA_INT, ValueLayout.ADDRESS, ValueLayout.ADDRESS, ValueLayout.ADDRESS));
            this.introspectSql = downcall(linker, lookup, "rpcql_mysql_introspect_sql",
                    FunctionDescriptor.of(ValueLayout.ADDRESS));
            this.stringFree = downcall(linker, lookup, "rpcql_mysql_string_free",
                    FunctionDescriptor.ofVoid(ValueLayout.ADDRESS));
        }

        private static MethodHandle downcall(Linker linker, SymbolLookup lookup, String name, FunctionDescriptor desc) {
            MemorySegment symbol = lookup.find(name)
                    .orElseThrow(() -> new RpcqlMysqlException("missing native symbol `" + name + "` in librpcql_mysql"));
            return linker.downcallHandle(symbol, desc);
        }
    }

    private static volatile NativeBindings defaultBindings;
    private static final ReentrantLock LOCK = new ReentrantLock();
    private static final Map<String, MemorySegment> MODULES = new HashMap<>();

    private Planner() {}

    public static String introspectSql() {
        NativeBindings lib = getDefaultBindings();
        try {
            MemorySegment ptr = (MemorySegment) lib.introspectSql.invokeExact();
            if (ptr == null || ptr.equals(MemorySegment.NULL)) {
                return "";
            }
            return ptr.reinterpret(Long.MAX_VALUE).getString(0, StandardCharsets.UTF_8);
        } catch (Throwable err) {
            throw new RpcqlMysqlException("rpcql_mysql_introspect_sql failed", err);
        }
    }

    public static PlannedSql planQuery(String moduleJson, String query, String argsJson) {
        NativeBindings lib = getDefaultBindings();
        String raw = invokePlan(lib, lib.planQueryJson, moduleJson, query, argsJson);
        PlannedSql parsed = decodePlan(raw);
        if (parsed == null) {
            throw new RpcqlMysqlException("rpcqlmysql: unexpected null query plan");
        }
        return parsed;
    }

    public static String planQueryValueJson(String moduleJson, String query, String argsJson) {
        NativeBindings lib = getDefaultBindings();
        return invokePlan(lib, lib.planQueryValueJson, moduleJson, query, argsJson);
    }

    /** Returns {@code null} when a dynamically composed {@code update} assigns zero columns. */
    public static PlannedSql planMod(String moduleJson, String modify, String argsJson) {
        NativeBindings lib = getDefaultBindings();
        String raw = invokePlan(lib, lib.planModJson, moduleJson, modify, argsJson);
        return decodePlan(raw);
    }

    public static void verifySchema(String moduleJson, String columnsJson) {
        Objects.requireNonNull(moduleJson, "moduleJson");
        Objects.requireNonNull(columnsJson, "columnsJson");
        NativeBindings lib = getDefaultBindings();
        LOCK.lock();
        try {
            MemorySegment modPtr = loadModuleLocked(lib, moduleJson);
            try (Arena arena = Arena.ofConfined()) {
                MemorySegment cCols = arena.allocateFrom(columnsJson, StandardCharsets.UTF_8);
                MemorySegment outErr = arena.allocate(ValueLayout.ADDRESS);
                int rc = (int) lib.verifySchemaJson.invokeExact(modPtr, cCols, outErr);
                if (rc != 0) {
                    throw new RpcqlMysqlException(takeError(lib, outErr));
                }
            }
        } catch (RpcqlMysqlException | Error err) {
            throw err;
        } catch (Throwable err) {
            throw new RpcqlMysqlException("rpcql_mysql_verify_schema_json failed", err);
        } finally {
            LOCK.unlock();
        }
    }

    private static String invokePlan(
            NativeBindings lib, MethodHandle fn, String moduleJson, String name, String argsJson) {
        Objects.requireNonNull(moduleJson, "moduleJson");
        Objects.requireNonNull(name, "name");
        Objects.requireNonNull(argsJson, "argsJson");
        LOCK.lock();
        try {
            MemorySegment modPtr = loadModuleLocked(lib, moduleJson);
            try (Arena arena = Arena.ofConfined()) {
                MemorySegment cName = arena.allocateFrom(name, StandardCharsets.UTF_8);
                MemorySegment cArgs = arena.allocateFrom(argsJson, StandardCharsets.UTF_8);
                MemorySegment outPlan = arena.allocate(ValueLayout.ADDRESS);
                MemorySegment outErr = arena.allocate(ValueLayout.ADDRESS);
                int rc = (int) fn.invokeExact(modPtr, cName, cArgs, outPlan, outErr);
                if (rc != 0) {
                    freeCString(lib, outPlan.get(ValueLayout.ADDRESS, 0));
                    throw new RpcqlMysqlException(takeError(lib, outErr));
                }
                return takeCString(lib, outPlan.get(ValueLayout.ADDRESS, 0));
            }
        } catch (RpcqlMysqlException | Error err) {
            throw err;
        } catch (Throwable err) {
            throw new RpcqlMysqlException("rpcql_mysql plan call failed", err);
        } finally {
            LOCK.unlock();
        }
    }

    private static MemorySegment loadModuleLocked(NativeBindings lib, String moduleJson) throws Throwable {
        MemorySegment cached = MODULES.get(moduleJson);
        if (cached != null) {
            return cached;
        }
        try (Arena arena = Arena.ofConfined()) {
            MemorySegment cJson = arena.allocateFrom(moduleJson, StandardCharsets.UTF_8);
            MemorySegment outMod = arena.allocate(ValueLayout.ADDRESS);
            MemorySegment outErr = arena.allocate(ValueLayout.ADDRESS);
            int rc = (int) lib.moduleLoad.invokeExact(cJson, outMod, outErr);
            if (rc != 0) {
                throw new RpcqlMysqlException(takeError(lib, outErr));
            }
            MemorySegment modPtr = outMod.get(ValueLayout.ADDRESS, 0);
            MODULES.put(moduleJson, modPtr);
            return modPtr;
        }
    }

    @SuppressWarnings("unchecked")
    private static PlannedSql decodePlan(String raw) {
        Object parsed = new JsonParser(raw).parseValue();
        if (parsed == null) {
            return null;
        }
        Map<String, Object> obj = (Map<String, Object>) parsed;
        String sql = (String) obj.get("sql");
        List<Object> rawParams = (List<Object>) obj.get("params");
        List<Object> params = new ArrayList<>(rawParams.size());
        for (Object item : rawParams) {
            Map<String, Object> param = (Map<String, Object>) item;
            String kind = (String) param.get("kind");
            switch (kind) {
                case "null" -> params.add(null);
                case "blob" -> params.add(Base64.getDecoder().decode((String) param.get("value")));
                case "int" -> params.add(((Number) param.get("value")).longValue());
                case "float8" -> params.add(((Number) param.get("value")).doubleValue());
                case "bool" -> params.add(param.get("value"));
                default -> params.add(param.get("value"));
            }
        }
        return new PlannedSql(sql, params);
    }

    private static String takeError(NativeBindings lib, MemorySegment outErrSlot) {
        String msg = takeCString(lib, outErrSlot.get(ValueLayout.ADDRESS, 0));
        return msg.isEmpty() ? "rpcqlmysql: unknown error" : msg;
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
        synchronized (Planner.class) {
            if (defaultBindings == null) {
                defaultBindings = loadBindings();
            }
            return defaultBindings;
        }
    }

    private static NativeBindings loadBindings() {
        List<String> tried = new ArrayList<>();
        IllegalArgumentException lastError = null;
        String envPath = System.getenv("RPCQL_MYSQL_LIB");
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
        throw new RpcqlMysqlException(
                "failed to load librpcql_mysql (tried: " + String.join(", ", tried)
                        + "; build with `cargo build -p rpcql-mysql` or set RPCQL_MYSQL_LIB)",
                lastError);
    }

    private static List<String> defaultLibraryNames() {
        String os = System.getProperty("os.name", "").toLowerCase(Locale.ROOT);
        if (os.contains("mac")) {
            return List.of("librpcql_mysql.dylib");
        }
        if (os.contains("win")) {
            return List.of("rpcql_mysql.dll", "librpcql_mysql.dll");
        }
        return List.of("librpcql_mysql.so");
    }

    private static List<Path> candidateSearchRoots() {
        List<Path> roots = new ArrayList<>();
        CodeSource source = Planner.class.getProtectionDomain().getCodeSource();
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

    private static final class JsonParser {
        private final String input;
        private int pos;

        JsonParser(String input) {
            this.input = input;
        }

        Object parseValue() {
            skipWs();
            return switch (peek()) {
                case '"' -> parseString();
                case '{' -> parseObject();
                case '[' -> parseArray();
                case 't' -> { expectLiteral("true"); yield Boolean.TRUE; }
                case 'f' -> { expectLiteral("false"); yield Boolean.FALSE; }
                case 'n' -> { expectLiteral("null"); yield null; }
                default -> parseNumber();
            };
        }

        private List<Object> parseArray() {
            expect('[');
            List<Object> list = new ArrayList<>();
            skipWs();
            if (peek() == ']') {
                pos++;
                return list;
            }
            while (true) {
                list.add(parseValue());
                skipWs();
                char ch = peek();
                if (ch == ',') {
                    pos++;
                } else if (ch == ']') {
                    pos++;
                    return list;
                } else {
                    throw new IllegalStateException("expected ',' or ']' at " + pos);
                }
            }
        }

        private Map<String, Object> parseObject() {
            expect('{');
            Map<String, Object> map = new LinkedHashMap<>();
            skipWs();
            if (peek() == '}') {
                pos++;
                return map;
            }
            while (true) {
                skipWs();
                String key = parseString();
                skipWs();
                expect(':');
                map.put(key, parseValue());
                skipWs();
                char ch = peek();
                if (ch == ',') {
                    pos++;
                } else if (ch == '}') {
                    pos++;
                    return map;
                } else {
                    throw new IllegalStateException("expected ',' or '}' at " + pos);
                }
            }
        }

        private String parseString() {
            expect('"');
            StringBuilder sb = new StringBuilder();
            while (pos < input.length()) {
                char ch = input.charAt(pos++);
                if (ch == '"') return sb.toString();
                if (ch == '\\') {
                    char esc = input.charAt(pos++);
                    switch (esc) {
                        case '"', '\\', '/' -> sb.append(esc);
                        case 'b' -> sb.append('\b');
                        case 'f' -> sb.append('\f');
                        case 'n' -> sb.append('\n');
                        case 'r' -> sb.append('\r');
                        case 't' -> sb.append('\t');
                        case 'u' -> {
                            sb.append((char) Integer.parseInt(input.substring(pos, pos + 4), 16));
                            pos += 4;
                        }
                        default -> throw new IllegalStateException("bad escape at " + pos);
                    }
                } else {
                    sb.append(ch);
                }
            }
            throw new IllegalStateException("unterminated JSON string");
        }

        private Number parseNumber() {
            int start = pos;
            if (peek() == '-') pos++;
            while (pos < input.length() && Character.isDigit(input.charAt(pos))) pos++;
            boolean isFloat = false;
            if (pos < input.length() && input.charAt(pos) == '.') {
                isFloat = true;
                pos++;
                while (pos < input.length() && Character.isDigit(input.charAt(pos))) pos++;
            }
            if (pos < input.length() && (input.charAt(pos) == 'e' || input.charAt(pos) == 'E')) {
                isFloat = true;
                pos++;
                if (pos < input.length() && (input.charAt(pos) == '+' || input.charAt(pos) == '-')) pos++;
                while (pos < input.length() && Character.isDigit(input.charAt(pos))) pos++;
            }
            String token = input.substring(start, pos);
            return isFloat ? Double.parseDouble(token) : Long.parseLong(token);
        }

        private void skipWs() {
            while (pos < input.length() && input.charAt(pos) <= ' ') pos++;
        }

        private char peek() {
            if (pos >= input.length()) throw new IllegalStateException("unexpected end of JSON");
            return input.charAt(pos);
        }

        private void expect(char expected) {
            if (peek() != expected) throw new IllegalStateException("expected '" + expected + "' at " + pos);
            pos++;
        }

        private void expectLiteral(String lit) {
            if (!input.startsWith(lit, pos)) throw new IllegalStateException("expected '" + lit + "' at " + pos);
            pos += lit.length();
        }
    }
}
