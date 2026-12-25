enum QuickDatabasePreset: String, CaseIterable, Identifiable {
    case postgres
    case mysql
    case redis

    var id: Self { self }

    var title: String {
        switch self {
        case .postgres: "PostgreSQL"
        case .mysql: "MySQL"
        case .redis: "Redis"
        }
    }

    var image: String {
        switch self {
        case .postgres: "postgres:17-alpine"
        case .mysql: "mysql:8.4"
        case .redis: "redis:7-alpine"
        }
    }

    var port: Int {
        switch self {
        case .postgres: 5432
        case .mysql: 3306
        case .redis: 6379
        }
    }

    var dataDirectory: String {
        switch self {
        case .postgres: "/var/lib/postgresql/data"
        case .mysql: "/var/lib/mysql"
        case .redis: "/data"
        }
    }

    var defaultName: String {
        switch self {
        case .postgres: "kiln-postgres"
        case .mysql: "kiln-mysql"
        case .redis: "kiln-redis"
        }
    }

    var username: String? {
        switch self {
        case .postgres: "kiln"
        case .mysql: "root"
        case .redis: nil
        }
    }

    var databaseName: String? {
        switch self {
        case .postgres, .mysql: "kiln"
        case .redis: nil
        }
    }

    var requiresPassword: Bool { self != .redis }

    func environment(password: String) -> [String] {
        switch self {
        case .postgres:
            [
                "POSTGRES_USER=kiln",
                "POSTGRES_PASSWORD=\(password)",
                "POSTGRES_DB=kiln",
                "PGDATA=/var/lib/postgresql/data/pgdata",
            ]
        case .mysql:
            ["MYSQL_ROOT_PASSWORD=\(password)", "MYSQL_DATABASE=kiln"]
        case .redis:
            []
        }
    }
}
