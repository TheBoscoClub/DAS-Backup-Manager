#include "backuphistory.h"
#include "dbusclient.h"
#include "filemodel.h"

#include <KLocalizedString>

#include <QAbstractTableModel>
#include <QDateTime>
#include <QEvent>
#include <QHeaderView>
#include <QIcon>
#include <QJsonArray>
#include <QJsonDocument>
#include <QJsonObject>
#include <QJsonValue>
#include <QLabel>
#include <QPushButton>
#include <QSortFilterProxyModel>
#include <QTableView>
#include <QVBoxLayout>
#include <QVector>

#include <algorithm>
#include <optional>

// ---------------------------------------------------------------------------
// BackupRunInfo — local struct for parsed JSON backup history entries
// ---------------------------------------------------------------------------

struct BackupRunInfo {
    qint64 id = 0;
    qint64 timestamp = 0;
    QString mode;
    bool success = false;
    qint64 durationSecs = 0;
    std::optional<qint64> snapsCreated; // no value: the run could not count
    std::optional<qint64> snapsSent;    // no value: the run could not count
    std::optional<qint64> bytesSent;    // no value: the run could not measure
    QStringList errors;
};

// ---------------------------------------------------------------------------
// BackupHistoryModel — private table model over the helper's history JSON
// ---------------------------------------------------------------------------

class BackupHistoryModel : public QAbstractTableModel
{
    Q_OBJECT

    // Bytes measured, or — when the size could not be measured (a run
    // stopped while btrbk ran, bd DAS-Backup-Manager-3lpr) — snapshots
    // counted as sent. An unmeasured size is never read as 0 bytes.
    static bool sentSomething(const BackupRunInfo &run)
    {
        if (run.bytesSent)
            return *run.bytesSent > 0;
        return run.snapsSent.value_or(0) > 0;
    }

public:
    // What the view sorts by: the shown value, except that the snapshot
    // column sorts by number with "unknown" below every count, instead of
    // comparing the text "unknown" with numbers.
    static constexpr int SortRole = Qt::UserRole;

    enum Column {
        Timestamp = 0,
        Mode,
        Duration,
        Status,
        SnapshotsCreated,
        Sent,
        Errors,
        ColumnCount
    };

    explicit BackupHistoryModel(QObject *parent = nullptr)
        : QAbstractTableModel(parent)
    {
    }

    void load(const QString &json)
    {
        beginResetModel();
        m_runs.clear();

        if (!json.isEmpty()) {
            const QJsonArray arr = QJsonDocument::fromJson(json.toUtf8()).array();
            for (const QJsonValue &v : arr) {
                const QJsonObject obj = v.toObject();
                QStringList errors;
                const QJsonArray errArr = obj.value(QLatin1String("errors")).toArray();
                for (const QJsonValue &e : errArr) {
                    errors.append(e.toString());
                }
                m_runs.append({
                    .id = obj.value(QLatin1String("id")).toInteger(),
                    .timestamp = obj.value(QLatin1String("timestamp")).toInteger(),
                    .mode = obj.value(QLatin1String("mode")).toString(),
                    .success = obj.value(QLatin1String("success")).toBool(),
                    .durationSecs = obj.value(QLatin1String("duration_secs")).toInteger(),
                    .snapsCreated = BackupHistoryView::countFromJson(
                        obj.value(QLatin1String("snaps_created"))),
                    .snapsSent = BackupHistoryView::countFromJson(
                        obj.value(QLatin1String("snaps_sent"))),
                    .bytesSent = BackupHistoryView::countFromJson(
                        obj.value(QLatin1String("bytes_sent"))),
                    .errors = errors,
                });
            }
        }
        endResetModel();
    }

    [[nodiscard]] int rowCount(const QModelIndex &parent = {}) const override
    {
        return parent.isValid() ? 0 : m_runs.size();
    }

    [[nodiscard]] int columnCount(const QModelIndex & /*parent*/ = {}) const override
    {
        return ColumnCount;
    }

    [[nodiscard]] QVariant data(const QModelIndex &index, int role = Qt::DisplayRole) const override
    {
        if (!index.isValid() || index.row() >= m_runs.size())
            return {};

        const BackupRunInfo &run = m_runs[index.row()];

        if (role == SortRole) {
            if (index.column() == SnapshotsCreated)
                return run.snapsCreated.value_or(-1); // a sort key, never shown
            role = Qt::DisplayRole;
        }

        if (role == Qt::DecorationRole) {
            if (index.column() == Status) {
                return run.success
                    ? QIcon::fromTheme(QStringLiteral("dialog-ok-apply"))
                    : QIcon::fromTheme(QStringLiteral("dialog-error"));
            }
            if (index.column() == Sent) {
                if (sentSomething(run))
                    return QIcon::fromTheme(QStringLiteral("dialog-ok-apply"));
                if (!run.success)
                    return QIcon::fromTheme(QStringLiteral("dialog-error"));
            }
        }

        if (role == Qt::TextAlignmentRole) {
            switch (index.column()) {
            case SnapshotsCreated:
            case Sent:
            case Errors:
                return static_cast<int>(Qt::AlignCenter | Qt::AlignVCenter);
            default:
                return static_cast<int>(Qt::AlignLeft | Qt::AlignVCenter);
            }
        }

        if (role != Qt::DisplayRole)
            return {};

        switch (index.column()) {
        case Timestamp:
            return QDateTime::fromSecsSinceEpoch(run.timestamp)
                .toString(QStringLiteral("yyyy-MM-dd hh:mm:ss"));

        case Mode:
            return run.mode;

        case Duration:
            return formatDuration(run.durationSecs);

        case Status:
            return run.success ? i18n("Success") : i18n("Failed");

        case SnapshotsCreated:
            if (run.snapsCreated)
                return *run.snapsCreated;
            return i18n("unknown");

        case Sent:
            if (sentSomething(run))
                return i18n("Yes");
            // A run that could not count what it sent did not send "no"
            // snapshots: it does not know.
            if (!run.snapsSent)
                return i18n("unknown");
            if (!run.success)
                return i18n("No");
            return QStringLiteral("—");

        case Errors:
            return run.errors.size();

        default:
            return {};
        }
    }

    [[nodiscard]] QVariant headerData(int section, Qt::Orientation orientation,
                                      int role = Qt::DisplayRole) const override
    {
        if (orientation != Qt::Horizontal || role != Qt::DisplayRole)
            return {};

        switch (section) {
        case Timestamp:        return i18n("Timestamp");
        case Mode:             return i18n("Mode");
        case Duration:         return i18n("Duration");
        case Status:           return i18n("Status");
        case SnapshotsCreated: return i18n("Snapshots");
        case Sent:             return i18n("Sent");
        case Errors:           return i18n("Errors");
        default:               return {};
        }
    }

private:
    static QString formatDuration(qint64 secs)
    {
        if (secs < 0)
            return QStringLiteral("—");

        const qint64 hours = secs / 3600;
        const qint64 minutes = (secs % 3600) / 60;
        const qint64 seconds = secs % 60;

        if (hours > 0)
            return QStringLiteral("%1h %2m").arg(hours).arg(minutes);
        if (minutes > 0)
            return QStringLiteral("%1m %2s").arg(minutes).arg(seconds);
        return QStringLiteral("%1s").arg(seconds);
    }

    QVector<BackupRunInfo> m_runs;
};

// BackupHistoryModel uses Q_OBJECT — include the moc output inline since the
// class is defined in a .cpp file (not exposed via a header).
#include "backuphistory.moc"

// ---------------------------------------------------------------------------
// BackupHistoryView
// ---------------------------------------------------------------------------

BackupHistoryView::BackupHistoryView(DBusClient *client, QWidget *parent)
    : QWidget(parent)
    , m_client(client)
{
    auto *layout = new QVBoxLayout(this);
    layout->setContentsMargins(8, 8, 8, 8);
    layout->setSpacing(6);

    auto *title = new QLabel(i18n("Backup History"), this);
    QFont titleFont = title->font();
    titleFont.setPointSize(titleFont.pointSize() + 2);
    titleFont.setBold(true);
    title->setFont(titleFont);
    layout->addWidget(title);

    m_model = new BackupHistoryModel(this);
    // Made before the first refresh, which sets whether it can be used.
    m_loadOlder = new QPushButton(QIcon::fromTheme(QStringLiteral("go-down")),
                                  i18n("Load older runs"), this);
    m_loadOlder->setObjectName(QStringLiteral("loadOlderRuns"));
    m_loadOlder->setToolTip(i18n("Show %1 more of the older backup runs", PageSize));
    connect(m_loadOlder, &QPushButton::clicked, this, &BackupHistoryView::loadOlder);

    m_proxy = new QSortFilterProxyModel(this);
    m_proxy->setSourceModel(m_model);
    m_proxy->setSortRole(BackupHistoryModel::SortRole);

    m_view = new QTableView(this);
    m_view->setModel(m_proxy);
    m_view->setSortingEnabled(true);
    m_view->setSelectionBehavior(QAbstractItemView::SelectRows);
    m_view->setSelectionMode(QAbstractItemView::SingleSelection);
    m_view->setAlternatingRowColors(true);
    m_view->setEditTriggers(QAbstractItemView::NoEditTriggers);
    m_view->setShowGrid(false);
    m_view->verticalHeader()->setVisible(false);

    QHeaderView *hh = m_view->horizontalHeader();
    hh->setStretchLastSection(true);
    hh->setSectionsClickable(true);
    hh->setSortIndicatorShown(true);
    connect(hh, &QHeaderView::sectionResized, this, [this](int column) {
        // The last column stretches: its width is never the user's.
        if (!m_fitting && column + 1 < BackupHistoryModel::ColumnCount)
            m_userSized.insert(column);
    });

    // Errors column stretches to fill remaining space; the others fit
    // their text, measured on every load, so the first one comes after the
    // view exists.
    refresh();

    // Sort by timestamp descending by default (most recent first)
    m_view->sortByColumn(BackupHistoryModel::Timestamp, Qt::DescendingOrder);

    layout->addWidget(m_view, 1);
    layout->addWidget(m_loadOlder, 0, Qt::AlignLeft);

    // Auto-refresh when a backup job completes
    connect(m_client, &DBusClient::jobFinished,
            this, &BackupHistoryView::refresh);
}

std::optional<qint64> BackupHistoryView::countFromJson(const QJsonValue &value)
{
    // null: the run could not count. undefined: a helper that did not send
    // the field. toInteger() would turn both into 0, a count of nothing.
    if (value.isNull() || value.isUndefined() || !value.isDouble())
        return std::nullopt;
    // -1 for a number that is not a whole qint64; below 0 is no count either.
    const qint64 count = value.toInteger(-1);
    if (count < 0)
        return std::nullopt;
    return count;
}

void BackupHistoryView::showHistory(const QString &json)
{
    m_model->load(json);
    fitColumns();
    // A full page may have older runs behind it; a short one is all there is.
    m_loadOlder->setEnabled(m_model->rowCount() >= m_limit);
}

void BackupHistoryView::fitColumns()
{
    // Measured from the font in use: fixed pixel widths cut Mode, Status,
    // Snapshots and Sent to "…" at a desktop's larger font (bd 5237.10).
    // Wide enough for every column before Errors: opened narrower, only the
    // timestamp showed (5237.5).
    m_fitting = true;
    int fixedColumns = 0;
    for (int c = 0; c + 1 < BackupHistoryModel::ColumnCount; ++c) {
        if (!m_userSized.contains(c)) {
            m_view->resizeColumnToContents(c);
            fixedColumns += m_view->columnWidth(c);
            continue;
        }
        // A column the user widened must not widen the window's minimum.
        const auto *items = static_cast<const QAbstractItemView *>(m_view);
        const int contents = std::max(items->sizeHintForColumn(c),
                                      m_view->horizontalHeader()->sectionSizeHint(c));
        fixedColumns += std::min(m_view->columnWidth(c), contents);
    }
    m_view->setMinimumWidth(fixedColumns + m_view->frameWidth() * 2);
    m_fitting = false;
}

void BackupHistoryView::changeEvent(QEvent *event)
{
    QWidget::changeEvent(event);
    // m_view is null while the constructor is still building.
    if (event->type() == QEvent::FontChange && m_view != nullptr)
        fitColumns();
}

void BackupHistoryView::refresh()
{
    showHistory(m_client->indexBackupHistory(m_limit));
}

void BackupHistoryView::loadOlder()
{
    m_limit += PageSize;
    refresh();
}
