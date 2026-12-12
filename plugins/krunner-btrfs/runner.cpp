#include <KPluginFactory>
#include <KRunner/AbstractRunner>
#include <KRunner/QueryMatch>
#include <KRunner/RunnerContext>

#include <QDesktopServices>
#include <QDir>
#include <QDebug>
#include <QFile>
#include <QFileInfo>
#include <QUrl>
#include <QVariantList>

#include <sqlite3.h>

namespace {

constexpr int MAX_RESULTS = 40;
constexpr int MIN_QUERY_LENGTH = 3;

QString defaultDatabasePath()
{
    const QString username = QFileInfo(QDir::homePath()).fileName();
    return QStringLiteral("/var/lib/btrfs-everything-%1/index.sqlite").arg(username);
}

QString quotedFtsQuery(QString query)
{
    query.replace(QLatin1Char('"'), QStringLiteral("\"\""));
    return QLatin1Char('"') + query + QLatin1Char('"');
}

} // namespace

class BtrfsEverythingRunner final : public KRunner::AbstractRunner
{
    Q_OBJECT

public:
    BtrfsEverythingRunner(QObject *parent,
                          const KPluginMetaData &metadata,
                          const QVariantList &arguments)
        : KRunner::AbstractRunner(parent, metadata)
    {
        Q_UNUSED(arguments);
        setMinLetterCount(MIN_QUERY_LENGTH);
    }

    void init() override
    {
        KRunner::AbstractRunner::init();
        m_databasePath =
            qEnvironmentVariable("BTRFS_EVERYTHING_DB", defaultDatabasePath());
    }

    void match(KRunner::RunnerContext &context) override
    {
        const QString query = context.query().trimmed();
        if (query.size() < MIN_QUERY_LENGTH || m_databasePath.isEmpty()) {
            return;
        }

        const QByteArray databasePath = QFile::encodeName(m_databasePath);
        sqlite3 *database = nullptr;
        const int openResult =
            sqlite3_open_v2(databasePath.constData(),
                            &database,
                            SQLITE_OPEN_READONLY | SQLITE_OPEN_NOMUTEX,
                            nullptr);
        if (openResult != SQLITE_OK) {
            if (database != nullptr) {
                qWarning() << "Could not open Btrfs Everything index:"
                           << sqlite3_errmsg(database);
                sqlite3_close(database);
            }
            return;
        }

        static constexpr char sql[] =
            "SELECT entries.path "
            "FROM entries_fts "
            "JOIN entries ON entries.id = entries_fts.rowid "
            "WHERE entries_fts MATCH ? "
            "ORDER BY bm25(entries_fts) "
            "LIMIT 40";
        sqlite3_stmt *statement = nullptr;
        const int prepareResult =
            sqlite3_prepare_v2(database, sql, -1, &statement, nullptr);
        if (prepareResult != SQLITE_OK) {
            qWarning() << "Could not query Btrfs Everything index:"
                       << sqlite3_errmsg(database);
            sqlite3_close(database);
            return;
        }

        const QByteArray ftsQuery = quotedFtsQuery(query).toUtf8();
        if (sqlite3_bind_text(statement,
                              1,
                              ftsQuery.constData(),
                              ftsQuery.size(),
                              SQLITE_TRANSIENT)
            != SQLITE_OK) {
            qWarning() << "Could not bind Btrfs Everything query:"
                       << sqlite3_errmsg(database);
            sqlite3_finalize(statement);
            sqlite3_close(database);
            return;
        }

        int result = SQLITE_OK;
        int rank = 0;
        while (context.isValid() && (result = sqlite3_step(statement)) == SQLITE_ROW) {
            const auto *rawPath = sqlite3_column_text(statement, 0);
            const int pathLength = sqlite3_column_bytes(statement, 0);
            if (rawPath == nullptr || pathLength <= 0) {
                continue;
            }
            const QString path =
                QString::fromUtf8(reinterpret_cast<const char *>(rawPath), pathLength);
            const QFileInfo fileInfo(path);

            KRunner::QueryMatch match(this);
            match.setId(path);
            match.setText(fileInfo.fileName().isEmpty() ? path : fileInfo.fileName());
            match.setSubtext(path);
            match.setData(path);
            match.setIconName(fileInfo.isDir() ? QStringLiteral("folder")
                                               : QStringLiteral("text-x-generic"));
            match.setMatchCategory(QStringLiteral("Files"));
            match.setRelevance(qMax(0.5, 1.0 - rank * 0.001));
            context.addMatch(match);
            ++rank;
        }
        if (context.isValid() && result != SQLITE_DONE && result != SQLITE_OK) {
            qWarning() << "Btrfs Everything query failed:" << sqlite3_errmsg(database);
        }
        sqlite3_finalize(statement);
        sqlite3_close(database);
    }

    void run(const KRunner::RunnerContext &context,
             const KRunner::QueryMatch &match) override
    {
        context.ignoreCurrentMatchForHistory();
        const QString path = match.data().toString();
        if (!path.isEmpty()) {
            QDesktopServices::openUrl(QUrl::fromLocalFile(path));
        }
    }

private:
    QString m_databasePath;
};

K_PLUGIN_CLASS_WITH_JSON(BtrfsEverythingRunner, "btrfs-everything.json")

#include "runner.moc"
