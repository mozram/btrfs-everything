#include <KPluginFactory>
#include <KRunner/AbstractRunner>
#include <KRunner/QueryMatch>
#include <KRunner/RunnerContext>

#include <QDesktopServices>
#include <QDebug>
#include <QElapsedTimer>
#include <QFileInfo>
#include <QLocalSocket>
#include <QUrl>
#include <QVariantList>

#include <QStringList>

namespace {

constexpr int MAX_RESULTS = 25;
constexpr int MIN_QUERY_LENGTH = 3;
constexpr int CONNECT_TIMEOUT_MS = 75;
constexpr int QUERY_TIMEOUT_MS = 200;
constexpr qsizetype MAX_RESPONSE_BYTES = 8 * 1024 * 1024;
const QString DEFAULT_SOCKET_PATH = QStringLiteral("/run/cari/search.sock");

QStringList querySocket(const QString &socketPath, const QString &query)
{
    if (query.contains(QLatin1Char('\n')) || query.contains(QLatin1Char('\r'))) {
        return {};
    }

    QLocalSocket socket;
    QElapsedTimer timer;
    timer.start();
    socket.connectToServer(socketPath);
    if (!socket.waitForConnected(CONNECT_TIMEOUT_MS)) {
        return {};
    }

    QByteArray request = QByteArray::number(MAX_RESULTS) + '\t' + query.toUtf8() + '\n';
    if (socket.write(request) != request.size()) {
        return {};
    }
    const int writeTimeout = qMax(0, QUERY_TIMEOUT_MS - static_cast<int>(timer.elapsed()));
    if (writeTimeout == 0 || !socket.waitForBytesWritten(writeTimeout)) {
        return {};
    }

    QByteArray response;
    while (timer.elapsed() < QUERY_TIMEOUT_MS) {
        if (socket.bytesAvailable() > 0) {
            response += socket.readAll();
            if (response.size() > MAX_RESPONSE_BYTES) {
                return {};
            }
        }
        if (socket.state() == QLocalSocket::UnconnectedState) {
            break;
        }
        const int remaining = QUERY_TIMEOUT_MS - static_cast<int>(timer.elapsed());
        if (remaining <= 0) {
            break;
        }
        if (!socket.waitForReadyRead(remaining)
            && socket.bytesAvailable() == 0
            && socket.state() != QLocalSocket::UnconnectedState) {
            return {};
        }
    }

    QStringList paths;
    for (const QByteArray &line : response.split('\n')) {
        if (!line.isEmpty()) {
            const QString path = QString::fromUtf8(line);
            if (!path.isEmpty()) {
                paths.append(path);
            }
        }
    }
    return paths;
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
        m_socketPath = qEnvironmentVariable("CARI_SOCKET", DEFAULT_SOCKET_PATH);
    }

    void match(KRunner::RunnerContext &context) override
    {
        const QString query = context.query().trimmed();
        if (query.size() < MIN_QUERY_LENGTH || m_socketPath.isEmpty()) {
            return;
        }

        int rank = 0;
        for (const QString &path : querySocket(m_socketPath, query)) {
            if (!context.isValid()) {
                break;
            }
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
    }

    void run(const KRunner::RunnerContext &context,
             const KRunner::QueryMatch &match) override
    {
        context.ignoreCurrentMatchForHistory();
        QString path = match.data().toString();
        if (!path.isEmpty()) {
            const QFileInfo fileInfo(path);
            if (!fileInfo.exists()) {
                path = fileInfo.absolutePath();
            }
            QDesktopServices::openUrl(QUrl::fromLocalFile(path));
        }
    }

private:
    QString m_socketPath;
};

K_PLUGIN_CLASS_WITH_JSON(BtrfsEverythingRunner, "btrfs-everything.json")

#include "runner.moc"
