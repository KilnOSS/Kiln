enum QuickDatabasePreset: String, CaseIterable, Identifiable {
    case postgres
    case mysql
    case mariadb
    case mongodb
    case redis
    case valkey

    var id: Self { self }

    var title: String {
        switch self {
        case .postgres: "PostgreSQL"
        case .mysql: "MySQL"
        case .mariadb: "MariaDB"
        case .mongodb: "MongoDB"
        case .redis: "Redis"
        case .valkey: "Valkey"
        }
    }

    var image: String {
        switch self {
        case .postgres: "postgres:17-alpine"
        case .mysql: "mysql:8.4"
        case .mariadb: "mariadb:11.4"
        case .mongodb: "mongo:8.0"
        case .redis: "redis:7-alpine"
        case .valkey: "valkey/valkey:8-alpine"
        }
    }

    var port: Int {
        switch self {
        case .postgres: 5432
        case .mysql, .mariadb: 3306
        case .mongodb: 27017
        case .redis, .valkey: 6379
        }
    }

    var dataDirectory: String {
        switch self {
        case .postgres: "/var/lib/postgresql/data"
        case .mysql, .mariadb: "/var/lib/mysql"
        case .mongodb: "/data/db"
        case .redis, .valkey: "/data"
        }
    }

    var defaultName: String {
        "kiln-\(rawValue)"
    }

    var username: String? {
        switch self {
        case .postgres, .mongodb: "kiln"
        case .mysql, .mariadb: "root"
        case .redis, .valkey: nil
        }
    }

    var databaseName: String? {
        switch self {
        case .postgres, .mysql, .mariadb: "kiln"
        case .mongodb: "admin"
        case .redis, .valkey: nil
        }
    }

    var requiresPassword: Bool { username != nil }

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
        case .mariadb:
            ["MARIADB_ROOT_PASSWORD=\(password)", "MARIADB_DATABASE=kiln"]
        case .mongodb:
            ["MONGO_INITDB_ROOT_USERNAME=kiln", "MONGO_INITDB_ROOT_PASSWORD=\(password)"]
        case .redis, .valkey:
            []
        }
    }
}
