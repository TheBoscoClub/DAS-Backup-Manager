// Headless smoke tests for the GUI (bd DAS-Backup-Manager-a59).
//
// The GUI had zero coverage: gui/CMakeLists.txt found Qt6::Test and included
// ECMAddTests, then added no tests at all, leaving a dependency that implied
// coverage which did not exist.
//
// Scope is deliberately smoke, not interaction. The GUI is a thin D-Bus view
// over btrdasd, whose logic is covered by the Rust suite; simulating clicks
// across every panel is what was deleted in March 2026 for being brittle. What
// is worth pinning here is the part with no Rust equivalent:
//
//   * pure formatting/mapping the user reads directly, and
//   * that every panel can be CONSTRUCTED when the helper is unavailable —
//     the common real-world state (helper not installed, not running, or
//     PolicyKit refusing), and the one most likely to crash on a null client.
//
// Runs under QT_QPA_PLATFORM=offscreen, so it needs no display and no session
// bus, which is what lets it run in CI.

#include <QTest>
#include <QApplication>
#include <QDBusConnection>
#include <QDBusMessage>
#include <QDBusPendingCall>
#include <QSignalSpy>
#include <QAbstractItemModel>
#include <QJsonValue>
#include <QJsonArray>
#include <QJsonDocument>
#include <QJsonObject>
#include <QFile>
#include <QCheckBox>
#include <QGroupBox>
#include <QLabel>
#include <QProgressBar>
#include <QPushButton>
#include <QRadioButton>
#include <QHeaderView>
#include <QTableView>
#include <QTableWidget>
#include <QComboBox>
#include <QLineEdit>
#include <QPlainTextEdit>
#include <QDateTimeEdit>
#include <QChart>
#include <QChartView>
#include <QDateTimeAxis>
#include <QLineSeries>

#include <algorithm>
#include <functional>
#include <optional>

#include "../src/dbusclient.h"
#include "../src/helperjobs.h"
#include "../src/recoverystatus.h"
#include "../src/recoverypanel.h"
#include "../src/filemodel.h"
#include "../src/healthdashboard.h"
#include "../src/backuphistory.h"
#include "../src/backuppanel.h"
#include "../src/configdialog.h"
#include "../src/coveragedialog.h"
#include "../src/raidacceptdialog.h"
#include "../src/backupsteps.h"
#include "../src/statustext.h"
#include "../src/panelconfig.h"
#include "../src/progresspanel.h"

class GuiSmokeTest : public QObject
{
    Q_OBJECT

private Q_SLOTS:
    // Fail closed: if the system bus connects anyway, every test that builds
    // a DBusClient would talk to a live helper. Stop before the first one.
    void initTestCase()
    {
        QVERIFY2(!QDBusConnection::systemBus().isConnected(),
                 "the system bus is reachable: these tests would drive a real btrdasd-helper");
    }

    // --- pure formatting ---------------------------------------------------

    void formatSize_data()
    {
        QTest::addColumn<qint64>("bytes");
        QTest::addColumn<QString>("expected");

        QTest::newRow("zero") << qint64(0) << QStringLiteral("0 B");
        // Boundaries are the part worth pinning: each is the last value before
        // the unit changes, where an off-by-one reads as a 1024x error.
        QTest::newRow("1023 B") << qint64(1023) << QStringLiteral("1023 B");
        QTest::newRow("1 KiB") << qint64(1024) << QStringLiteral("1.0 KiB");
        QTest::newRow("1 MiB") << qint64(1024LL * 1024) << QStringLiteral("1.0 MiB");
        QTest::newRow("1 GiB") << qint64(1024LL * 1024 * 1024) << QStringLiteral("1.0 GiB");
        // Above GiB the unit stops climbing, so a 4 TB drive reads in GiB.
        QTest::newRow("1 TiB stays GiB")
            << qint64(1024LL * 1024 * 1024 * 1024) << QStringLiteral("1024.0 GiB");
    }

    void formatSize()
    {
        QFETCH(qint64, bytes);
        QFETCH(QString, expected);
        QCOMPARE(FileModel::formatSize(bytes), expected);
    }

    // --- A helper restart ends the jobs it was running (bd hoh) ------------

    void aHelperRestartEndsEveryOpenJobWithoutAResult()
    {
        // The old helper exits without a JobFinished for the jobs it ran (an
        // upgrade restarts it): the GUI must not wait for one forever.
        HelperJobs jobs;
        jobs.started(QStringLiteral("job-1"));
        jobs.started(QStringLiteral("job-2"));
        jobs.finished(QStringLiteral("job-1"));
        QCOMPARE(jobs.ownerChanged(QString(), QStringLiteral(":1.5")), QStringList{});
        QCOMPARE(jobs.ownerChanged(QStringLiteral(":1.5"), QStringLiteral(":1.9")),
                 QStringList{QStringLiteral("job-2")});
        QCOMPARE(jobs.ownerChanged(QStringLiteral(":1.9"), QString()), QStringList{});
        jobs.started(QStringLiteral("job-3"));
        QCOMPARE(jobs.ownerChanged(QStringLiteral(":1.9"), QString()),
                 QStringList{QStringLiteral("job-3")});
        // A job refused at once can finish before the reply that names it
        // arrives: it is never opened, so a later restart does not report
        // it as ended without a result.
        HelperJobs early;
        early.finished(QStringLiteral("job-4"));
        early.started(QStringLiteral("job-4"));
        QCOMPARE(early.ownerChanged(QStringLiteral(":1.9"), QString()), QStringList{});
        QVERIFY(HelperJobs::endedSummary().contains(QStringLiteral("helper")));
        QVERIFY(HelperJobs::endedSummary().contains(QStringLiteral("history")));
    }

    // --- D-Bus error mapping ----------------------------------------------

    void mapsKnownDBusErrorsToActionableText()
    {
        // The message the user gets when the helper is missing must say what to
        // do about it, not echo D-Bus's raw wording.
        const QString unknown = DBusClient::mapDBusError(
            QStringLiteral("org.freedesktop.DBus.Error.ServiceUnknown"),
            QStringLiteral("The name is not activatable"));
        QVERIFY(unknown.contains(QStringLiteral("btrdasd-helper")));
        QVERIFY(!unknown.contains(QStringLiteral("not activatable")));

        QCOMPARE(DBusClient::mapDBusError(
                     QStringLiteral("org.freedesktop.DBus.Error.TimedOut"),
                     QStringLiteral("raw")),
                 QStringLiteral("D-Bus call timed out."));

        QVERIFY(DBusClient::mapDBusError(
                    QStringLiteral("org.freedesktop.PolicyKit1.Error.NotAuthorized"),
                    QStringLiteral("raw"))
                    .contains(QStringLiteral("PolicyKit")));
    }

    void passesUnknownDBusErrorsThroughUnchanged()
    {
        // Anything unrecognised must reach the user verbatim rather than being
        // flattened into a generic string that hides the cause.
        const QString raw = QStringLiteral("Connection reset by peer");
        QCOMPARE(DBusClient::mapDBusError(QStringLiteral("org.example.Whatever"), raw),
                 raw);
    }

    // --- construction with no helper --------------------------------------

    void clientReportsUnavailableWithoutAHelper()
    {
        DBusClient client;
        // No system-bus helper exists in the test environment, so this is the
        // unavailable path — and it must say why rather than failing silently.
        if (!client.isAvailable()) {
            QVERIFY(!client.unavailableReason().isEmpty());
        }
    }

    void panelsConstructWhenTheHelperIsUnavailable()
    {
        DBusClient client;

        // Each panel is built against a client with no reachable helper. This is
        // the ordinary state on a machine where btrdasd-helper is not installed,
        // and the one where a missing null-check surfaces as a crash on launch.
        HealthDashboard health(&client);
        QVERIFY(health.metaObject() != nullptr);

        BackupHistoryView history(&client);
        QVERIFY(history.metaObject() != nullptr);

        ProgressPanel progress(&client);
        QVERIFY(progress.metaObject() != nullptr);
    }

    // --- Cancel says "Cancelling…" until the job really ends (bd yq2) ------
    //
    // A cancel stops the job at its next safe boundary, which can be the end
    // of a long send: the button must not look as if nothing happened, nor
    // offer to cancel again, until JobFinished arrives.

    void cancelButtonSaysCancellingUntilTheJobFinishes()
    {
        DBusClient client;
        ProgressPanel panel(&client);
        auto *cancel = panel.findChild<QPushButton *>(QStringLiteral("cancelButton"));
        QVERIFY(cancel != nullptr);

        panel.onJobStarted(QStringLiteral("job-1"), QStringLiteral("Backup"));
        QCOMPARE(cancel->text(), QStringLiteral("Cancel"));
        QVERIFY(cancel->isEnabled());

        // Not clicked: on a host with the helper running that would send a
        // real JobCancel. The helper accepting it is what cancelJob reacts to.
        panel.showCancelRequested();
        QCOMPARE(cancel->text(), QStringLiteral("Cancelling…"));
        QVERIFY(!cancel->isEnabled());

        // Another job's end changes nothing.
        panel.onJobFinished(QStringLiteral("job-2"), true, QStringLiteral("x"));
        QCOMPARE(cancel->text(), QStringLiteral("Cancelling…"));

        panel.onJobFinished(QStringLiteral("job-1"), false,
                            QStringLiteral("cancelled after mounting the sources"));
        QCOMPARE(cancel->text(), QStringLiteral("Cancel"));
        QVERIFY(!cancel->isEnabled());

        // The next job starts with a usable button.
        panel.onJobStarted(QStringLiteral("job-3"), QStringLiteral("Backup"));
        QCOMPARE(cancel->text(), QStringLiteral("Cancel"));
        QVERIFY(cancel->isEnabled());
    }

    // --- a long summary wraps; it never widens the window -------------------
    //
    // A cancelled recovery-OS session ends with every last line of the
    // script joined into one summary, thousands of characters. In a label
    // that does not wrap, that length became the dock's minimum width and
    // pushed the main window past four screens (2026-10-20).

    // --- a stage with nothing to count runs busy, never a false 0% ----------
    //
    // "Sending snapshots" is one btrbk call: the bar read 0% for the whole
    // send and then jumped to 100 (bd iic8). The helper marks such a stage
    // with a negative percentage.

    void anUncountedStageShowsABusyBarUntilProgressOrTheEnd()
    {
        DBusClient client;
        ProgressPanel panel(&client);
        auto *bar = panel.findChild<QProgressBar *>();
        QVERIFY(bar != nullptr);

        panel.onJobStarted(QStringLiteral("job-1"), QStringLiteral("Backup"));
        panel.onJobProgress(QStringLiteral("job-1"), QStringLiteral("Sending snapshots"), -1, QString());
        QCOMPARE(bar->minimum(), 0);
        QCOMPARE(bar->maximum(), 0);

        // A counted event brings the percentage back.
        panel.onJobProgress(QStringLiteral("job-1"), QStringLiteral("progress"), 40, QString());
        QCOMPARE(bar->maximum(), 100);
        QCOMPARE(bar->value(), 40);

        // Ended while busy, failed or not: the bar stops.
        panel.onJobProgress(QStringLiteral("job-1"), QStringLiteral("Sending snapshots"), -1, QString());
        panel.onJobFinished(QStringLiteral("job-1"), false, QStringLiteral("btrbk failed"));
        QCOMPARE(bar->maximum(), 100);

        // And the next job starts counted.
        panel.onJobProgress(QStringLiteral("job-1"), QStringLiteral("Sending snapshots"), -1, QString());
        panel.onJobStarted(QStringLiteral("job-2"), QStringLiteral("Backup"));
        QCOMPARE(bar->maximum(), 100);
        QCOMPARE(bar->value(), 0);
    }

    void aLongSummaryWrapsAndNeverWidensThePanel()
    {
        DBusClient client;
        ProgressPanel panel(&client);
        const QString summary = QStringLiteral("kept (exit 3): ")
            + QStringLiteral("a line the session script printed; ").repeated(120)
            // and a token no wrap can break (a device path, a URL)
            + QStringLiteral("/dev/disk/by-id/") + QStringLiteral("x").repeated(400);

        panel.onJobStarted(QStringLiteral("job-1"), QStringLiteral("Recovery OS"));
        panel.onJobProgress(QStringLiteral("job-1"), summary, 10, QString());
        QVERIFY2(panel.minimumSizeHint().width() < 1000,
                 qPrintable(QStringLiteral("stage width %1").arg(panel.minimumSizeHint().width())));

        panel.onJobFinished(QStringLiteral("job-1"), false, summary);
        QVERIFY2(panel.minimumSizeHint().width() < 1000,
                 qPrintable(QStringLiteral("summary width %1").arg(panel.minimumSizeHint().width())));

        // Still all there to read: wrapped in the label, whole in its tooltip.
        // (a kept session's summary is shown as the words for it, script lines whole)
        const QString shownText = keptWords(summary, false);
        QLabel *shown = nullptr;
        for (auto *label : panel.findChildren<QLabel *>())
            if (label->text() == shownText)
                shown = label;
        QVERIFY(shown != nullptr);
        QVERIFY(shown->wordWrap());
        QCOMPARE(shown->toolTip(), shownText);
        QVERIFY(shownText.contains(summary.mid(QStringLiteral("kept (exit 3): ").size())));
    }

    // --- recovery-OS session words (bd DAS-Backup-Manager-coyx, z5od, 343p) --

    void aKeptSessionIsNotAFailureAndSaysHowToGiveTheDriveBack()
    {
        const QString kept = QStringLiteral("kept (exit 3): the recovery OS is still running; A skipped");
        QVERIFY(sessionKept(kept));
        QVERIFY(!sessionKept(QStringLiteral("failed (exit 3): x")));
        QVERIFY(!sessionKept(QStringLiteral("stopped at upgrade (exit 7): x")));
        QVERIFY(!sessionKept(QStringLiteral("clean")));

        const QString words = keptWords(kept, true);
        QVERIFY2(words.startsWith(QStringLiteral("Cancelled")), qPrintable(words));
        QVERIFY(keptWords(kept, false).startsWith(QStringLiteral("Kept")));
        QVERIFY(words.contains(QStringLiteral("still running in its VM")));
        QVERIFY(words.contains(shutDownInVmWords()));
        QVERIFY(words.contains(QStringLiteral("End session")));
        QVERIFY(words.contains(QStringLiteral("A skipped"))); // the script's own lines stay
        QVERIFY(!words.contains(QStringLiteral("Failed")));

        // A cancel from the GUI: the helper puts "cancelled — " in front
        // (progress::OrderedProgress::finish). Seen live 2026-11-21: the
        // panel read red "Failed" for exactly this summary.
        const QString cancelled = QStringLiteral(u"cancelled — kept (exit 3): stderr: Nothing was detached");
        QVERIFY2(sessionKept(cancelled), qPrintable(cancelled));
        const QString cancelledWords = keptWords(cancelled, false);
        QVERIFY2(cancelledWords.startsWith(QStringLiteral("Cancelled")), qPrintable(cancelledWords));
        QVERIFY(cancelledWords.contains(QStringLiteral("Nothing was detached")));
        QVERIFY(!cancelledWords.contains(QStringLiteral(u"cancelled —")));
        QVERIFY(!sessionKept(QStringLiteral(u"cancelled — stopped after mounting the sources")));

        // The one instruction names the VM and says the drive stays on.
        QVERIFY(shutDownInVmWords().contains(QStringLiteral("inside its VM")));
        QVERIFY(shutDownInVmWords().contains(QStringLiteral("drive and the enclosure stay on")));
    }

    void theProgressPanelShowsAKeptSessionAsKeptNotFailed()
    {
        DBusClient client;
        ProgressPanel panel(&client);
        const QString kept = QStringLiteral("kept (exit 3): the recovery OS is still running");
        panel.onJobStarted(QStringLiteral("job-1"), QStringLiteral("Recovery OS session"));
        panel.showCancelRequested();
        panel.onJobFinished(QStringLiteral("job-1"), false, kept);
        QLabel *op = panel.findChild<QLabel *>(QStringLiteral("operationLabel"));
        QLabel *stage = panel.findChild<QLabel *>(QStringLiteral("stageLabel"));
        auto *bar = panel.findChild<QProgressBar *>();
        QVERIFY(op && stage && bar);
        QVERIFY2(op->text() != QStringLiteral("Failed"), qPrintable(op->text()));
        QVERIFY2(op->text().startsWith(QStringLiteral("Cancelled")), qPrintable(op->text()));
        QVERIFY2(stage->text().contains(QStringLiteral("still running in its VM")), qPrintable(stage->text()));
        QVERIFY(!bar->styleSheet().contains(QStringLiteral("#cc0000"))); // no red bar

        // Not cancelled here: Kept; and a real failure still fails.
        panel.onJobStarted(QStringLiteral("job-2"), QStringLiteral("Recovery OS session"));
        panel.onJobFinished(QStringLiteral("job-2"), false, kept);
        QVERIFY2(op->text().startsWith(QStringLiteral("Kept")), qPrintable(op->text()));
        panel.onJobStarted(QStringLiteral("job-3"), QStringLiteral("Recovery OS session"));
        panel.onJobFinished(QStringLiteral("job-3"), false, QStringLiteral("stopped at upgrade (exit 7): x"));
        QCOMPARE(op->text(), QStringLiteral("Failed"));
        QVERIFY(bar->styleSheet().contains(QStringLiteral("#cc0000")));
    }

    // bd DAS-Backup-Manager-eg4j.14: a session the script refused for a stale
    // boot record never started; one Record press is the remedy. The progress
    // panel and the notification said "Failed" for it (2026-11-21 field case).
    void theProgressPanelShowsARecordRefusalAsNotStartedNotFailed()
    {
        DBusClient client;
        ProgressPanel panel(&client);
        const QString refused = QStringLiteral(
            "failed (exit 1): stderr: [system-recovery-B-2tb] REFUSED: the record was made before this drive's last VM "
            "session ended (2026-11-21 14:53 UTC): the OS may have changed in it -- let the next backup run, with this "
            "drive attached, record it again, or record it now, without a backup: sudo btrdasd recovery-os record "
            "system-recovery-B-2tb; stderr: WARNING: system-recovery-A-2tb is not started");
        panel.onJobStarted(QStringLiteral("job-1"), QStringLiteral("Recovery OS session"));
        panel.onJobFinished(QStringLiteral("job-1"), false, refused);
        QLabel *op = panel.findChild<QLabel *>(QStringLiteral("operationLabel"));
        QLabel *stage = panel.findChild<QLabel *>(QStringLiteral("stageLabel"));
        auto *bar = panel.findChild<QProgressBar *>();
        QVERIFY(op && stage && bar);
        QCOMPARE(op->text(), QStringLiteral("Not started"));
        // The reason leads, set apart behind the status word, and the label
        // shows it as structure; the script's whole text is the tooltip
        // (bd DAS-Backup-Manager-3gzs.12).
        QCOMPARE(stage->textFormat(), Qt::RichText);
        QVERIFY2(stage->text().startsWith(QStringLiteral("<p><b style=\"color:#cc0000\">NOT STARTED</b>&nbsp; the record was made before")),
                 qPrintable(stage->text()));
        QVERIFY(stage->text().contains(QStringLiteral("Record button")));
        QVERIFY(stage->toolTip().contains(recordRefusalWords(refused).toHtmlEscaped().left(80)));
        QVERIFY(!bar->styleSheet().contains(QStringLiteral("#cc0000"))); // no red bar

        // A real failure after it is still a red Failed.
        panel.onJobStarted(QStringLiteral("job-2"), QStringLiteral("Recovery OS session"));
        panel.onJobFinished(QStringLiteral("job-2"), false, QStringLiteral("stopped at upgrade (exit 7): x"));
        QCOMPARE(op->text(), QStringLiteral("Failed"));
        QVERIFY(bar->styleSheet().contains(QStringLiteral("#cc0000")));
        QVERIFY2(stage->text().startsWith(QStringLiteral("<p><b style=\"color:#cc0000\">FAILED</b>&nbsp; stopped at upgrade (exit 7): x</p>")),
                 qPrintable(stage->text()));
        // ... and the field case's whole summary is one the shared rule (which
        // the notification title also asks) recognises.
        QVERIFY(sessionRefusedForRecord(refused));

        // Only a session job: a backup declined while a record job holds the
        // lock names that holder, and is not a record refusal.
        panel.onJobStarted(QStringLiteral("job-3"), QStringLiteral("Backup"));
        panel.onJobFinished(QStringLiteral("job-3"), false,
                            QStringLiteral("A backup is already running -- declining (held by btrdasd recovery-os "
                                           "record pid 42)"));
        QCOMPARE(op->text(), QStringLiteral("Failed"));
    }

    void anAttendedSessionAtItsOperatorPhaseSaysWhatTheOperatorDoes()
    {
        QVERIFY(isOperatorWaitStage(QStringLiteral("system-recovery-B-2tb:wait")));
        QVERIFY(!isOperatorWaitStage(QStringLiteral("system-recovery-B-2tb:boot")));
        QVERIFY(!isOperatorWaitStage(QStringLiteral("Sending snapshots")));
        QVERIFY(operatorWaitWords().contains(shutDownInVmWords()));

        DBusClient client;
        ProgressPanel panel(&client);
        QLabel *hint = panel.findChild<QLabel *>(QStringLiteral("operatorHint"));
        QVERIFY(hint != nullptr);
        QVERIFY(hint->isHidden());
        panel.onJobStarted(QStringLiteral("job-1"), QStringLiteral("Recovery OS session"));
        panel.onJobProgress(QStringLiteral("job-1"), QStringLiteral("system-recovery-B-2tb:start"), 5, QString());
        QVERIFY(hint->isHidden());
        panel.onJobProgress(QStringLiteral("job-1"), QStringLiteral("system-recovery-B-2tb:wait"), 11, QString());
        QVERIFY(!hint->isHidden());
        QCOMPARE(hint->text(), operatorWaitWords());
        QVERIFY(!hint->toolTip().isEmpty());
        panel.onJobProgress(QStringLiteral("job-1"), QStringLiteral("system-recovery-B-2tb:boot"), 15, QString());
        QVERIFY(hint->isHidden());

        // Ended or replaced by another job while waiting: gone.
        panel.onJobProgress(QStringLiteral("job-1"), QStringLiteral("system-recovery-B-2tb:wait"), 11, QString());
        QVERIFY(!hint->isHidden());
        panel.onJobFinished(QStringLiteral("job-1"), true, QStringLiteral("clean"));
        QVERIFY(hint->isHidden());
        panel.onJobProgress(QStringLiteral("job-1"), QStringLiteral("system-recovery-B-2tb:wait"), 11, QString());
        panel.onJobStarted(QStringLiteral("job-2"), QStringLiteral("Backup"));
        QVERIFY(hint->isHidden());
    }

    // --- backup history: an unknown count is "unknown", never 0 -------------
    //
    // A run that could not count its snapshots is stored with NULL counts and
    // reaches the GUI as JSON null (bd DAS-Backup-Manager-6wt). QJsonValue's
    // toInteger() turns null into 0 — a count of nothing — so the view must
    // tell them apart.

    void countFromJsonTellsUnknownFromZero()
    {
        QCOMPARE(BackupHistoryView::countFromJson(QJsonValue(qint64(53))),
                 std::optional<qint64>(53));
        QCOMPARE(BackupHistoryView::countFromJson(QJsonValue(0)), std::optional<qint64>(0));
        QVERIFY(!BackupHistoryView::countFromJson(QJsonValue(QJsonValue::Null)).has_value());
        QVERIFY(!BackupHistoryView::countFromJson(QJsonValue(QJsonValue::Undefined)).has_value());
        QVERIFY(!BackupHistoryView::countFromJson(QJsonValue(-1)).has_value());
        QVERIFY(!BackupHistoryView::countFromJson(QJsonValue(2.5)).has_value());
        QVERIFY(!BackupHistoryView::countFromJson(QJsonValue(QStringLiteral("5"))).has_value());
    }

    // The view asked for the newest 50 runs and nothing older could be shown
    // (bd DAS-Backup-Manager-5237.5): a full page offers the older runs, a short
    // one says there are none, and each request asks for 50 more. The counts
    // columns fit without widening the view by hand.
    void historyLoadsOlderRunsOnRequest()
    {
        DBusClient client;
        BackupHistoryView view(&client);
        const auto page = [](int n) {
            QStringList rows;
            for (int i = 0; i < n; ++i)
                rows << QStringLiteral(R"({"id": %1, "timestamp": %2, "mode": "incremental",
                    "success": true, "duration_secs": 60, "snaps_created": 1,
                    "snaps_sent": 1, "bytes_sent": 1, "errors": []})")
                            .arg(1000 - i)
                            .arg(1791000000 - i * 86400);
            return QStringLiteral("[%1]").arg(rows.join(QLatin1Char(',')));
        };
        auto *older = view.findChild<QPushButton *>(QStringLiteral("loadOlderRuns"));
        QVERIFY2(older != nullptr, "no way to reach older runs");
        QVERIFY(!older->toolTip().isEmpty());
        QCOMPARE(view.property("historyLimit").toLongLong(), qint64(50));
        view.showHistory(page(50));
        QVERIFY2(older->isEnabled(), "a full page may have older runs");
        view.showHistory(page(3));
        QVERIFY2(!older->isEnabled(), "a short page is everything there is");
        view.showHistory(page(50));
        older->click();
        QCOMPARE(view.property("historyLimit").toLongLong(), qint64(100));

        const auto *table = view.findChild<QTableView *>();
        QVERIFY(table != nullptr);
        int counts = 0;
        for (int c = 0; c + 1 < table->model()->columnCount(); ++c)
            counts += table->columnWidth(c);
        QVERIFY2(table->minimumWidth() >= counts, "the count columns are cut off");
    }

    void historyColumnsFitTheirTextAtAnyFontSize()
    {
        // Seen live 2026-11-11 (bd 5237.10): at the desktop's font size the
        // fixed pixel widths cut Mode, Status, Snapshots and Sent to "…".
        DBusClient client;
        BackupHistoryView view(&client);
        QFont big = view.font();
        big.setPointSize(20);
        view.setFont(big);
        view.showHistory(QStringLiteral(R"([
            {"id": 2, "timestamp": 1791000000, "mode": "incremental", "success": false,
             "duration_secs": 2615, "snaps_created": null, "snaps_sent": null,
             "bytes_sent": 0, "errors": ["btrbk: exit code 10"]},
            {"id": 1, "timestamp": 1790900000, "mode": "incremental", "success": true,
             "duration_secs": 4740, "snaps_created": 128, "snaps_sent": 64,
             "bytes_sent": 1, "errors": []}])"));
        const auto *table = view.findChild<QTableView *>();
        QVERIFY(table != nullptr);
        const auto *hh = table->horizontalHeader();
        for (int c = 0; c + 1 < table->model()->columnCount(); ++c) {
            // Public on the base class, protected on QTableView.
            const auto *items = static_cast<const QAbstractItemView *>(table);
            const int need = std::max(items->sizeHintForColumn(c), hh->sectionSizeHint(c));
            QVERIFY2(table->columnWidth(c) >= need,
                     qPrintable(QStringLiteral("column %1 (%2) is %3 px, its text needs %4")
                                    .arg(c)
                                    .arg(table->model()->headerData(c, Qt::Horizontal).toString())
                                    .arg(table->columnWidth(c))
                                    .arg(need)));
        }
        int counts = 0;
        for (int c = 0; c + 1 < table->model()->columnCount(); ++c)
            counts += table->columnWidth(c);
        QVERIFY2(table->minimumWidth() >= counts, "the minimum width no longer covers the columns");

        // A refresh of a shown view (a job finished, Load older runs) must
        // still measure every row: the one run that could not count sits 40
        // rows down, off screen. Measured from the text itself, not from the
        // view's own size hint.
        view.resize(900, 300);
        view.show();
        QVERIFY(QTest::qWaitForWindowExposed(&view));
        QStringList rows;
        for (int i = 0; i < 50; ++i)
            rows << QStringLiteral(R"({"id": %1, "timestamp": %2, "mode": "full",
                "success": %3, "duration_secs": 60, "snaps_created": %4,
                "snaps_sent": %4, "bytes_sent": %5, "errors": []})")
                        .arg(1000 - i)
                        .arg(1791000000 - i * 86400)
                        .arg(i == 40 ? QStringLiteral("false") : QStringLiteral("true"))
                        .arg(i == 40 ? QStringLiteral("null") : QStringLiteral("1"))
                        .arg(i == 40 ? 0 : 1);
        view.showHistory(QStringLiteral("[%1]").arg(rows.join(QLatin1Char(','))));
        const QFontMetrics fm(table->font());
        int unknownRow = -1;
        for (int r = 0; r < table->model()->rowCount(); ++r)
            if (table->model()->index(r, 5).data().toString() == QStringLiteral("unknown"))
                unknownRow = r;
        QVERIFY(unknownRow >= 0);
        const QModelIndex unknownCell = table->model()->index(unknownRow, 5);
        QVERIFY2(!table->viewport()->rect().intersects(table->visualRect(unknownCell)),
                 "the uncounted run must be off screen for this check");
        const QString unknown = unknownCell.data().toString();
        QVERIFY2(table->columnWidth(5) > fm.horizontalAdvance(unknown),
                 qPrintable(QStringLiteral("Sent is %1 px, an off-screen \"unknown\" needs %2")
                                .arg(table->columnWidth(5))
                                .arg(fm.horizontalAdvance(unknown))));
    }

    // bd DAS-Backup-Manager-3gzs.1: a column the user dragged keeps its width
    // through a refresh, and a font change measures the others again.
    void historyKeepsADraggedColumnAndRefitsAfterAFontChange()
    {
        DBusClient client;
        BackupHistoryView view(&client);
        const QString json = QStringLiteral(R"([{"id": 1, "timestamp": 1790900000,
            "mode": "incremental", "success": true, "duration_secs": 4740,
            "snaps_created": 128, "snaps_sent": 64, "bytes_sent": 1, "errors": []}])");
        view.showHistory(json);
        view.resize(900, 300);
        view.show();
        QVERIFY(QTest::qWaitForWindowExposed(&view));
        auto *table = view.findChild<QTableView *>();
        QVERIFY(table != nullptr);
        const int dragged = table->columnWidth(1) + 150;
        const int minimum = table->minimumWidth();
        table->horizontalHeader()->resizeSection(1, dragged);
        view.showHistory(json);
        QCOMPARE(table->columnWidth(1), dragged);
        // A widened column does not widen the window's minimum.
        QCOMPARE(table->minimumWidth(), minimum);

        const int before = table->columnWidth(0);
        QFont big = view.font();
        big.setPointSize(24);
        view.setFont(big);
        QCoreApplication::processEvents();
        QVERIFY2(table->columnWidth(0) > before,
                 qPrintable(QStringLiteral("column 0 stayed %1 px after the font grew").arg(before)));
        QCOMPARE(table->columnWidth(1), dragged);
    }

    void historyShowsAnUnknownCountAsUnknown()
    {
        DBusClient client;
        BackupHistoryView view(&client);
        // The helper's JSON, newest first: a failed run that could not count,
        // then two that did — 53 snapshots, and a measured 0.
        view.showHistory(QStringLiteral(R"([
            {"id": 290, "timestamp": 1791000000, "mode": "full", "success": false,
             "duration_secs": 516, "snaps_created": null, "snaps_sent": null,
             "bytes_sent": 0, "errors": ["btrbk: exit code 10"]},
            {"id": 289, "timestamp": 1790900000, "mode": "incremental", "success": true,
             "duration_secs": 300, "snaps_created": 53, "snaps_sent": 94,
             "bytes_sent": 4096, "errors": []},
            {"id": 288, "timestamp": 1790800000, "mode": "incremental", "success": true,
             "duration_secs": 300, "snaps_created": 0, "snaps_sent": 0,
             "bytes_sent": 0, "errors": []}
        ])"));

        const auto *table = view.findChild<QTableView *>();
        QVERIFY(table != nullptr);
        QAbstractItemModel *model = table->model();
        QCOMPARE(model->rowCount(), 3);
        int column = -1;
        for (int c = 0; c < model->columnCount(); ++c) {
            if (model->headerData(c, Qt::Horizontal).toString() == QStringLiteral("Snapshots"))
                column = c;
        }
        QVERIFY(column >= 0);
        const auto shown = [&] {
            QStringList cells;
            for (int r = 0; r < model->rowCount(); ++r)
                cells << model->index(r, column).data().toString();
            return cells;
        };

        // As the view opens: newest first.
        QCOMPARE(shown(), (QStringList{QStringLiteral("unknown"), QStringLiteral("53"),
                                       QStringLiteral("0")}));
        // Sorted on the column: by number, with "unknown" below every count.
        model->sort(column, Qt::AscendingOrder);
        QCOMPARE(shown(), (QStringList{QStringLiteral("unknown"), QStringLiteral("0"),
                                       QStringLiteral("53")}));
        model->sort(column, Qt::DescendingOrder);
        QCOMPARE(shown(), (QStringList{QStringLiteral("53"), QStringLiteral("0"),
                                       QStringLiteral("unknown")}));
    }

    void historyShowsASentCountItCouldNotTakeAsUnknownNotAsNo()
    {
        DBusClient client;
        BackupHistoryView view(&client);
        // Newest first: a run stopped during btrbk that sent snapshots and
        // could not measure their size (bytes NULL, bd DAS-Backup-Manager-3lpr),
        // a failed run that could not count (NULL), a failed run that counted
        // nothing sent (a measured 0), a clean run that sent bytes, and a clean
        // run with nothing to send.
        view.showHistory(QStringLiteral(R"([
            {"id": 5, "timestamp": 1791100000, "mode": "incremental", "success": false,
             "duration_secs": 60, "snaps_created": 3, "snaps_sent": 3,
             "bytes_sent": null, "errors": ["stopped"]},
            {"id": 4, "timestamp": 1791000000, "mode": "full", "success": false,
             "duration_secs": 5, "snaps_created": null, "snaps_sent": null,
             "bytes_sent": 0, "errors": ["btrbk: exit code 10"]},
            {"id": 3, "timestamp": 1790900000, "mode": "full", "success": false,
             "duration_secs": 5, "snaps_created": 2, "snaps_sent": 0,
             "bytes_sent": 0, "errors": ["target not mounted"]},
            {"id": 2, "timestamp": 1790800000, "mode": "incremental", "success": true,
             "duration_secs": 5, "snaps_created": 3, "snaps_sent": 3,
             "bytes_sent": 4096, "errors": []},
            {"id": 1, "timestamp": 1790700000, "mode": "incremental", "success": true,
             "duration_secs": 5, "snaps_created": 0, "snaps_sent": 0,
             "bytes_sent": 0, "errors": []}
        ])"));
        const auto *table = view.findChild<QTableView *>();
        QVERIFY(table != nullptr);
        QAbstractItemModel *model = table->model();
        QCOMPARE(model->rowCount(), 5);
        int column = -1;
        for (int c = 0; c < model->columnCount(); ++c) {
            if (model->headerData(c, Qt::Horizontal).toString() == QStringLiteral("Sent"))
                column = c;
        }
        QVERIFY(column >= 0);
        QStringList cells;
        for (int r = 0; r < model->rowCount(); ++r)
            cells << model->index(r, column).data().toString();
        QCOMPARE(cells, (QStringList{QStringLiteral("Yes"), QStringLiteral("unknown"),
                                     QStringLiteral("No"), QStringLiteral("Yes"),
                                     QStringLiteral("\u2014")}));
    }

    void backupStepsMapToTheHelpersKeys()
    {
        const BackupSteps all;
        const QVariantMap map = all.toDBus();
        QCOMPARE(map.keys(), (QStringList{QStringLiteral("boot_archive"), QStringLiteral("email"),
                                          QStringLiteral("index"), QStringLiteral("send"),
                                          QStringLiteral("snapshot")}));
        // One box at a time: each reaches its own key and no other.
        const QList<std::pair<bool BackupSteps::*, QString>> boxes{
            {&BackupSteps::snapshot, QStringLiteral("snapshot")},
            {&BackupSteps::send, QStringLiteral("send")},
            {&BackupSteps::bootArchive, QStringLiteral("boot_archive")},
            {&BackupSteps::index, QStringLiteral("index")},
            {&BackupSteps::email, QStringLiteral("email")},
        };
        for (const auto &[member, key] : boxes) {
            BackupSteps s;
            s.*member = false;
            const QVariantMap m = s.toDBus();
            for (auto it = m.cbegin(); it != m.cend(); ++it) {
                QCOMPARE(it.value().metaType().id(), QMetaType::Bool);
                QCOMPARE(it.value().toBool(), it.key() != key);
            }
        }
    }

    void nothingToRunWithoutSnapshotOrSend()
    {
        BackupSteps s;
        QVERIFY(s.runsBtrbk());
        s.snapshot = false;
        QVERIFY(s.runsBtrbk());
        s.send = false;
        QVERIFY(!s.runsBtrbk());
        s.snapshot = true;
        QVERIFY(s.runsBtrbk());
    }

    void fileModelIsEmptyWithoutAReachableHelper()
    {
        // An unreachable helper must leave an empty model, not throw or abort —
        // the GUI opens before anyone has run a backup, and on a machine where
        // btrdasd-helper is not installed at all.
        //
        // This used to pass a nonexistent database path. It cannot any more:
        // the helper resolves the index path itself from the canonical config
        // and no longer accepts one from the caller (bd DAS-Backup-Manager-gko).
        DBusClient client;
        FileModel model(&client);
        QCOMPARE(model.rowCount(QModelIndex()), 0);
    }

    // --- backup panel config reading (bd DAS-Backup-Manager-51j6, 28il) ------
    //
    // The panel shows what the helper's PanelConfigGet returns: JSON from the
    // parsed config. It used to read ConfigGet's TOML line by line, which a
    // hand-written file defeats; the fixture's cases are the ones it got wrong.

private:
    static QString liveShapedPanel()
    {
        return QStringLiteral(
            "{\"sources\":[\"nvme\",\"ssd\"],"
            "\"targets\":[\"primary-22tb\",\"system-recovery-B-2tb\"],"
            "\"boot_enabled\":true}");
    }

    static QString bootPanel(bool enabled)
    {
        return enabled ? QStringLiteral("{\"sources\":[],\"targets\":[],\"boot_enabled\":true}")
                       : QStringLiteral("{\"sources\":[],\"targets\":[],\"boot_enabled\":false}");
    }

    // gui/tests/fixtures/panel-config.json is written by a config.rs test:
    // each case's TOML and what the helper's PanelConfigGet returns for it.
    static QJsonArray panelCases()
    {
        QFile f(QStringLiteral(PANEL_FIXTURE_PATH));
        if (!f.open(QIODevice::ReadOnly))
            return {};
        return QJsonDocument::fromJson(f.readAll()).array();
    }

private Q_SLOTS:
    // What the panel shows for each case the line reader got wrong: a spaced
    // [ boot ] header, boot = { enabled = false }, a spaced [[ source ]]
    // header, a [[target]] inside a multi-line string, an escaped label.
    void panelShowsWhatTheHelperParsedForEveryFixtureCase()
    {
        const QJsonArray cases = panelCases();
        QCOMPARE(cases.size(), 5);
        struct Want {
            QString name;
            QStringList sources;
            QStringList targets;
            bool boot;
        };
        const QList<Want> wants = {
            {QStringLiteral("spaced boot header"), {QStringLiteral("s")}, {QStringLiteral("t")}, false},
            {QStringLiteral("inline boot table"), {QStringLiteral("s")}, {QStringLiteral("t")}, false},
            {QStringLiteral("spaced source header"), {QStringLiteral("s")}, {QStringLiteral("t")}, true},
            {QStringLiteral("header inside a multi-line string"), {QStringLiteral("s")}, {QStringLiteral("t")}, true},
            {QStringLiteral("escaped label"), {QStringLiteral("a\"b")}, {QStringLiteral("lit")}, true},
        };
        for (qsizetype i = 0; i < cases.size(); ++i) {
            const QJsonObject c = cases.at(i).toObject();
            const Want &w = wants.at(i);
            QCOMPARE(c[QStringLiteral("case")].toString(), w.name);
            const QByteArray panel =
                QJsonDocument(c[QStringLiteral("panel")].toObject()).toJson(QJsonDocument::Compact);
            const std::optional<PanelConfig> got = parsePanelJson(QString::fromUtf8(panel));
            QVERIFY2(got.has_value(), qPrintable(w.name));
            QCOMPARE(got->sources, w.sources);
            QCOMPARE(got->targets, w.targets);
            QCOMPARE(got->bootEnabled, w.boot);
        }
    }

    void panelJsonThatIsNotTheContractIsNotGuessedAt()
    {
        QVERIFY(!parsePanelJson(QString()).has_value());
        QVERIFY(!parsePanelJson(QStringLiteral("[boot]\nenabled = false\n")).has_value());
        QVERIFY(!parsePanelJson(QStringLiteral("{\"sources\":[],\"targets\":[]}")).has_value());
        QVERIFY(!parsePanelJson(QStringLiteral("{\"sources\":[1],\"targets\":[],\"boot_enabled\":true}")).has_value());
        QVERIFY(!parsePanelJson(QStringLiteral("{\"sources\":[],\"targets\":[],\"boot_enabled\":\"no\"}")).has_value());
        const auto ok = parsePanelJson(liveShapedPanel());
        QVERIFY(ok.has_value());
        QCOMPARE(ok->sources, (QStringList{QStringLiteral("nvme"), QStringLiteral("ssd")}));
        QVERIFY(ok->bootEnabled);
    }

    void savedStatusSaysWhenTheSaveWroteKeysIn()
    {
        const QString typed = QStringLiteral("[general]\n");
        QCOMPARE(ConfigDialog::savedStatus(typed, typed), QStringLiteral("Configuration saved successfully."));
        QVERIFY(ConfigDialog::savedStatus(typed, typed + QStringLiteral("[boot]\n"))
                    .contains(QLatin1String("written into the file")));
        QVERIFY(ConfigDialog::savedStatus(typed, QString()).contains(QLatin1String("Reload")));
    }

    // --- subvolume coverage: list and accept (bd sp78.4) ---------------------

    // bd DAS-Backup-Manager-su1b.11: the RAID-1 accept is offered only after
    // a preview that succeeded and the label typed exactly; with no helper the
    // preview fails and nothing is offered.
    void raidAcceptDialogOffersAcceptOnlyForTheExactLabelAfterAPreview()
    {
        DBusClient client; // no helper reachable in this suite
        RaidAcceptDialog dlg(&client, QStringLiteral("primary"));
        auto *accept = dlg.findChild<QPushButton *>(QStringLiteral("raidAcceptButton"));
        auto *typed = dlg.findChild<QLineEdit *>(QStringLiteral("raidAcceptLabelEdit"));
        auto *text = dlg.findChild<QPlainTextEdit *>(QStringLiteral("raidAcceptExplanation"));
        QVERIFY(accept && typed && text);
        for (QPushButton *b : dlg.findChildren<QPushButton *>())
            QVERIFY2(!b->toolTip().isEmpty(), qPrintable(b->text()));
        QVERIFY(!typed->toolTip().isEmpty());
        // The unavailable helper: no preview, and the label alone offers nothing.
        typed->setText(QStringLiteral("primary"));
        QVERIFY(!dlg.acceptOffered());
        QVERIFY(!accept->isEnabled());
        // A preview: only the exact label offers Accept.
        QVERIFY(dlg.applyPreview(true, QStringLiteral("Target 'primary' ... is refused for split brain.")));
        QVERIFY(text->toPlainText().contains(QStringLiteral("split brain")));
        QVERIFY(accept->isEnabled());
        for (const char *wrong : {"primar", "primary ", "PRIMARY", ""}) {
            typed->setText(QString::fromLatin1(wrong));
            QVERIFY2(!accept->isEnabled(), wrong);
        }
        typed->setText(QStringLiteral("primary"));
        QVERIFY(accept->isEnabled());
        // A failed preview takes the offer back.
        QVERIFY(!dlg.applyPreview(false, QStringLiteral("nothing to accept")));
        QVERIFY(!accept->isEnabled());
        QVERIFY(text->toPlainText().isEmpty());

        // The target view offers it, with a tooltip, once a row is selected.
        HealthDashboard health(&client);
        auto *open = health.findChild<QPushButton *>(QStringLiteral("healthRaidAcceptButton"));
        QVERIFY(open);
        QVERIFY(!open->toolTip().isEmpty());
        QVERIFY2(!open->isEnabled(), "offered with no target selected");
    }

    void coverageDialogShowsTheDroppedPairsAndAcceptsOnlyASelectedOne()
    {
        // CoverageList's JSON as `subvol coverage list --json` prints it
        // (coverage::list_json, pinned by its Rust tests); placeholders only.
        const QString json = QStringLiteral(
            "{\"accepted\":[],\"dropped\":["
            "{\"volume\":\"/ssd\",\"subvolume\":\"@data\",\"target\":\"big\","
            "\"dropped_since\":\"2026-10-03\",\"drop_rule\":\"excluded by pattern '@data' ([subvolumes].exclude); no config entry names it\"},"
            "{\"volume\":\"/ssd\",\"subvolume\":\".\",\"target\":\"small\","
            "\"dropped_since\":\"2026-10-04\",\"drop_rule\":\"target_labels of source 'ssd' no longer names 'small'\"}"
            "],\"state\":{\"checks\":2}}");
        DBusClient client;
        CoverageDialog dlg(&client);
        QVERIFY(dlg.applyJson(json));

        auto *table = dlg.findChild<QTableWidget *>(QStringLiteral("coverageTable"));
        QVERIFY(table);
        QCOMPARE(table->rowCount(), 2);
        const auto cell = [table](int r, int c) { return table->item(r, c)->text(); };
        QCOMPARE(cell(0, 0), QStringLiteral("/ssd"));
        QCOMPARE(cell(0, 1), QStringLiteral("@data"));
        QCOMPARE(cell(0, 2), QStringLiteral("big"));
        QCOMPARE(cell(0, 3), QStringLiteral("2026-10-03"));
        QVERIFY2(cell(0, 4).startsWith(QStringLiteral("excluded by pattern '@data'")), qPrintable(cell(0, 4)));
        // The top level reads as the CLI writes it
        QCOMPARE(cell(1, 1), QStringLiteral(". (top level)"));
        QCOMPARE(cell(1, 2), QStringLiteral("small"));

        auto *accept = dlg.findChild<QPushButton *>(QStringLiteral("coverageAcceptButton"));
        QVERIFY(accept);
        QVERIFY(!accept->toolTip().isEmpty());
        QVERIFY2(!accept->isEnabled(), "Accept with nothing selected");
        // Every button has a tooltip (house rule)
        for (QPushButton *b : dlg.findChildren<QPushButton *>())
            QVERIFY2(!b->toolTip().isEmpty(), qPrintable(b->text()));
        // One selected pair enables it; clearing the selection disables it again
        table->selectRow(1);
        QVERIFY(accept->isEnabled());
        table->clearSelection();
        QVERIFY(!accept->isEnabled());

        // Not CoverageList's JSON: no rows, and the status says so
        QVERIFY(!dlg.applyJson(QStringLiteral("not json")));
        QCOMPARE(table->rowCount(), 0);
        QVERIFY(!accept->isEnabled());
        // None dropped: no rows, and nothing to accept
        QVERIFY(dlg.applyJson(QStringLiteral("{\"accepted\":[],\"dropped\":[],\"state\":null}")));
        QCOMPARE(table->rowCount(), 0);
        QVERIFY(!accept->isEnabled());
    }

    void aCoverageWarningInTheFinishedSummaryOffersTheCoverageDialog()
    {
        DBusClient client;
        ProgressPanel panel(&client);
        auto *review = panel.findChild<QPushButton *>(QStringLiteral("coverageReviewButton"));
        QVERIFY(review);
        QVERIFY(!review->toolTip().isEmpty());
        QSignalSpy asked(&panel, &ProgressPanel::coverageReviewRequested);

        // The finish text as backup.rs builds it (coverage::message_line)
        panel.onJobStarted(QStringLiteral("job-1"), QStringLiteral("Backup"));
        QVERIFY(review->isHidden());
        panel.onJobFinished(QStringLiteral("job-1"), true,
                            QStringLiteral("Backup complete; subvolume coverage WARN: "
                                           "2 subvolume/target pairs no longer backed up"));
        QVERIFY2(!review->isHidden(), "a coverage warning offers the dialog");
        review->click();
        QCOMPARE(asked.count(), 1);

        // The next job starts without it, and a clean finish never shows it
        panel.onJobStarted(QStringLiteral("job-2"), QStringLiteral("Backup"));
        QVERIFY(review->isHidden());
        panel.onJobFinished(QStringLiteral("job-2"), true, QStringLiteral("Backup complete"));
        QVERIFY(review->isHidden());
    }

    // --- backup panel logic, driven with injected config text ---------------

private:
    struct PanelParts {
        QCheckBox *snapshot = nullptr;
        QCheckBox *send = nullptr;
        QCheckBox *boot = nullptr;
        QPushButton *dryRun = nullptr;
        QPushButton *run = nullptr;
        QRadioButton *full = nullptr;
        QRadioButton *incremental = nullptr;
        bool ok() const
        {
            return snapshot && send && boot && dryRun && run && full && incremental;
        }
    };

    static PanelParts partsOf(BackupPanel &panel)
    {
        PanelParts p;
        p.snapshot = panel.findChild<QCheckBox *>(QStringLiteral("snapshotCheck"));
        p.send = panel.findChild<QCheckBox *>(QStringLiteral("sendCheck"));
        p.boot = panel.findChild<QCheckBox *>(QStringLiteral("bootArchiveCheck"));
        p.dryRun = panel.findChild<QPushButton *>(QStringLiteral("dryRunButton"));
        p.run = panel.findChild<QPushButton *>(QStringLiteral("runButton"));
        const auto radios = panel.findChildren<QRadioButton *>();
        for (QRadioButton *r : radios) {
            if (r->text() == QLatin1String("Full"))
                p.full = r;
            else if (r->text() == QLatin1String("Incremental"))
                p.incremental = r;
        }
        return p;
    }

private Q_SLOTS:
    void panelButtonsNeedSnapshotOrSend()
    {
        DBusClient client; // no helper: its own config comes back empty
        BackupPanel panel(&client);
        panel.applyConfig(liveShapedPanel());
        const PanelParts p = partsOf(panel);
        QVERIFY(p.ok());

        QVERIFY(p.dryRun->isEnabled());
        QVERIFY(p.run->isEnabled());
        p.snapshot->setChecked(false);
        QVERIFY(p.run->isEnabled()); // Send alone is enough
        p.send->setChecked(false);
        QVERIFY(!p.dryRun->isEnabled());
        QVERIFY(!p.run->isEnabled());
        p.send->setChecked(true);
        QVERIFY(p.dryRun->isEnabled());
        QVERIFY(p.run->isEnabled());
    }

    void panelButtonsNeedASourceAndATarget()
    {
        DBusClient client;
        BackupPanel panel(&client);
        const PanelParts p = partsOf(panel);
        QVERIFY(p.ok());
        // No helper and no injected text: nothing to tick, so nothing to run
        QVERIFY(!p.run->isEnabled());
        panel.applyConfig(liveShapedPanel());
        QVERIFY(p.run->isEnabled());
        const auto boxes = panel.findChildren<QCheckBox *>();
        for (QCheckBox *cb : boxes) {
            const QString label = cb->property("originalLabel").toString();
            if (label == QLatin1String("primary-22tb") || label == QLatin1String("system-recovery-B-2tb"))
                cb->setChecked(false);
        }
        QVERIFY(!p.run->isEnabled()); // targets all unticked
    }

    // With no helper, Run must not wait for a reply that cannot come: the
    // client drops the call without a signal, so a panel that marked the job
    // running stayed disabled until restart (bd DAS-Backup-Manager-qxxv).
    void panelRunWithNoHelperLeavesRunEnabled()
    {
        DBusClient client;
        QVERIFY(!client.isAvailable()); // CTest's dead system bus
        BackupPanel panel(&client);
        panel.applyConfig(liveShapedPanel());
        const PanelParts p = partsOf(panel);
        QVERIFY(p.ok());
        QVERIFY(p.run->isEnabled());
        p.run->click();
        // The drop is announced queued, after the click marked the request.
        QTRY_VERIFY2(p.run->isEnabled(), "Run disabled, waiting for a job that never starts");
    }

    void panelBootTooltipFollowsTheMode()
    {
        DBusClient client;
        BackupPanel panel(&client);
        panel.applyConfig(liveShapedPanel());
        const PanelParts p = partsOf(panel);
        QVERIFY(p.ok());
        QVERIFY(p.incremental->isChecked());
        const QString incremental = p.boot->toolTip();
        p.full->setChecked(true);
        const QString full = p.boot->toolTip();
        QVERIFY(!incremental.isEmpty());
        QVERIFY(!full.isEmpty());
        QVERIFY(incremental != full);
        p.incremental->setChecked(true);
        QCOMPARE(p.boot->toolTip(), incremental);
    }

    void panelBootArchiveFollowsTheConfig()
    {
        DBusClient client;
        BackupPanel panel(&client);
        const PanelParts p = partsOf(panel);
        QVERIFY(p.ok());
        const QString on = bootPanel(true);
        const QString off = bootPanel(false);

        panel.applyConfig(on);
        QVERIFY(p.boot->isEnabled());
        QVERIFY(p.boot->isChecked());

        panel.applyConfig(off);
        QVERIFY(!p.boot->isEnabled());
        QVERIFY(!p.boot->isChecked());
        QVERIFY(p.boot->toolTip().contains(QLatin1String("enabled = false")));
        // A mode toggle while disabled keeps it disabled with the reason
        p.full->setChecked(true);
        QVERIFY(!p.boot->isEnabled());
        QVERIFY(!p.boot->isChecked());
        QVERIFY(p.boot->toolTip().contains(QLatin1String("enabled = false")));

        // Re-enabled on reload: usable again, and ticked (the default)
        panel.applyConfig(on);
        QVERIFY(p.boot->isEnabled());
        QVERIFY(p.boot->isChecked());
        QVERIFY(!p.boot->toolTip().contains(QLatin1String("enabled = false")));
    }

    void panelBootUntickByTheUserSurvivesModeToggles()
    {
        DBusClient client;
        BackupPanel panel(&client);
        panel.applyConfig(bootPanel(true));
        const PanelParts p = partsOf(panel);
        QVERIFY(p.boot);
        QVERIFY(p.full);
        QVERIFY(p.incremental);
        p.boot->setChecked(false); // the user's own untick
        p.full->setChecked(true);
        p.incremental->setChecked(true);
        QVERIFY(!p.boot->isChecked());
    }

    // Rows the panel shows now (no event-loop turn: a deferred delete must not count)
    static int rowsShown(BackupPanel &panel, int &boxes, int &labels)
    {
        boxes = 0;
        labels = 0;
        const auto groups = panel.findChildren<QGroupBox *>();
        for (QGroupBox *g : groups) {
            if (g->title() != QLatin1String("Sources") && g->title() != QLatin1String("Targets"))
                continue;
            boxes += g->findChildren<QCheckBox *>().size();
            labels += g->findChildren<QLabel *>().size();
        }
        return boxes + labels;
    }

    void panelReloadDoesNotDuplicateRows()
    {
        DBusClient client;
        BackupPanel panel(&client);
        int boxes = 0, labels = 0;
        // No helper: loadConfig() takes the placeholder-label path
        rowsShown(panel, boxes, labels);
        QCOMPARE(labels, 2);
        QMetaObject::invokeMethod(&panel, "loadConfig", Qt::DirectConnection);
        rowsShown(panel, boxes, labels);
        QCOMPARE(labels, 2);

        panel.applyConfig(liveShapedPanel());
        rowsShown(panel, boxes, labels);
        const int firstBoxes = boxes;
        QVERIFY(firstBoxes > 0);
        QCOMPARE(labels, 0);
        panel.applyConfig(liveShapedPanel());
        rowsShown(panel, boxes, labels);
        QCOMPARE(boxes, firstBoxes);
        QCOMPARE(labels, 0);
        QMetaObject::invokeMethod(&panel, "loadConfig", Qt::DirectConnection);
        rowsShown(panel, boxes, labels);
        QCOMPARE(boxes, 0);
        QCOMPARE(labels, 2);
    }

    void panelButtonsFollowTheBackupJob()
    {
        DBusClient client;
        BackupPanel panel(&client);
        panel.applyConfig(liveShapedPanel());
        const PanelParts p = partsOf(panel);
        QVERIFY(p.ok());
        QVERIFY(p.run->isEnabled());

        p.run->click(); // job requested
        QVERIFY(!p.run->isEnabled());
        QVERIFY(!p.dryRun->isEnabled());
        Q_EMIT client.jobStarted(QStringLiteral("job-1"), QStringLiteral("BackupRun"));
        QVERIFY(!p.run->isEnabled());

        // Selection toggles meanwhile
        const auto boxes = panel.findChildren<QCheckBox *>();
        for (QCheckBox *cb : boxes) {
            if (!cb->property("originalLabel").isValid())
                continue;
            cb->setChecked(false);
            cb->setChecked(true);
        }
        p.send->setChecked(false);
        p.send->setChecked(true);
        QVERIFY(!p.run->isEnabled());
        QVERIFY(!p.dryRun->isEnabled());

        // A config reload meanwhile
        panel.applyConfig(liveShapedPanel());
        QVERIFY(!p.run->isEnabled());

        // Another operation failing, or another job finishing, is not this job ending
        Q_EMIT client.errorOccurred(QStringLiteral("PanelConfigGet"), QStringLiteral("x"));
        QVERIFY(!p.run->isEnabled());
        Q_EMIT client.jobFinished(QStringLiteral("job-other"), true, QString());
        QVERIFY(!p.run->isEnabled());

        // This job finishing is
        Q_EMIT client.jobFinished(QStringLiteral("job-1"), true, QString());
        QVERIFY(p.run->isEnabled());
        QVERIFY(p.dryRun->isEnabled());
    }

    void panelButtonsComeBackWhenTheJobFinishesBeforeItsReply()
    {
        DBusClient client;
        BackupPanel panel(&client);
        panel.applyConfig(liveShapedPanel());
        const PanelParts p = partsOf(panel);
        QVERIFY(p.ok());
        p.run->click();
        QVERIFY(!p.run->isEnabled());
        // A refusal ends at once: the signal beats the method reply
        Q_EMIT client.jobFinished(QStringLiteral("job-9"), false, QStringLiteral("refused"));
        Q_EMIT client.jobStarted(QStringLiteral("job-9"), QStringLiteral("BackupRun"));
        QVERIFY(p.run->isEnabled());
        QVERIFY(p.dryRun->isEnabled());
        // Counter-case: a finish for a different id does not end the next job
        p.run->click();
        Q_EMIT client.jobFinished(QStringLiteral("job-other"), true, QString());
        Q_EMIT client.jobStarted(QStringLiteral("job-10"), QStringLiteral("BackupRun"));
        QVERIFY(!p.run->isEnabled());
    }

    void panelButtonsComeBackWhenTheCallItselfFails()
    {
        DBusClient client;
        BackupPanel panel(&client);
        panel.applyConfig(liveShapedPanel());
        const PanelParts p = partsOf(panel);
        QVERIFY(p.ok());
        p.run->click();
        QVERIFY(!p.run->isEnabled());
        Q_EMIT client.errorOccurred(QStringLiteral("BackupRun"), QStringLiteral("denied"));
        QVERIFY(p.run->isEnabled());
    }

    // TigerVNC's viewer takes a UNIX socket path as its server; remote-viewer's
    // unix-path is SPICE-only and gvncviewer takes host:display (found on the
    // host, 2026-10-09: the first form failed with 'host != NULL').
    void consoleCommandIsTigerVncOnTheUnixSocket()
    {
        const auto [program, args] = DBusClient::consoleCommand(QStringLiteral("/run/das-recovery-os-vm/x/vnc.sock"));
        QCOMPARE(program, QStringLiteral("vncviewer"));
        QCOMPARE(args, QStringList{QStringLiteral("/run/das-recovery-os-vm/x/vnc.sock")});
    }

    void sessionEndUsesATenMinuteTimeout()
    {
        DBusClient client;
        QCOMPARE(client.sessionEndTimeoutMs(), 600000);
    }

    void recoveryCallsOnAnUnavailableHelperAnswerEmptyNotSilent()
    {
        DBusClient client;
        if (client.isAvailable())
            QSKIP("a helper is reachable; this pins the unavailable path");
        QSignalSpy status(&client, &DBusClient::recoveryOsStatusResult);
        client.recoveryOsStatusAsync();
        QCOMPARE(status.count(), 1);
        QVERIFY(status.at(0).at(0).toString().isEmpty());
        QSignalSpy end(&client, &DBusClient::recoveryOsSessionEndResult);
        client.recoveryOsSessionEnd(QStringLiteral("system-recovery-A-2tb"));
        QCOMPARE(end.count(), 1);
        QVERIFY(!end.at(0).at(1).toBool());
        // Schedule and console say so at once, naming their method (bd v173 item 8)
        QSignalSpy err(&client, &DBusClient::errorOccurred);
        client.recoveryOsScheduleSet({QStringLiteral("a")}, 4102444800, QString());
        client.recoveryOsConsole(QStringLiteral("a"));
        QCOMPARE(err.count(), 2);
        QCOMPARE(err.at(0).at(0).toString(), QStringLiteral("RecoveryOsScheduleSet"));
        QCOMPARE(err.at(1).at(0).toString(), QStringLiteral("RecoveryOsConsole"));
        QVERIFY(!err.at(0).at(1).toString().isEmpty());
    }

    // --- Recovery drives: the status document (8249 stage 3) ----------------
    //
    // gui/tests/fixtures/recovery-status.json is written by a panel.rs test
    // from a fixed scripted scenario and must equal status_json's output
    // byte for byte; this side parses the same file. Drive A: a record
    // (verdict may), a running helper job, a missed schedule, 2 clean runs.
    // Drive B: no record, every part unreadable.

    static QByteArray fixture()
    {
        QFile f(QStringLiteral(RECOVERY_FIXTURE_PATH));
        if (!f.open(QIODevice::ReadOnly))
            return {};
        return f.readAll();
    }

    void parseReadsEveryPartOfTheFixture()
    {
        QString err;
        const auto doc = RecoveryDocument::parse(fixture(), &err);
        QVERIFY2(doc.has_value(), qPrintable(err));
        QCOMPARE(doc->schema, 1);
        QCOMPARE(doc->maxAgeDays, 60);
        QCOMPARE(doc->today, QStringLiteral("2026-10-09"));
        QCOMPARE(doc->pair.modeDefault, QStringLiteral("sequential"));
        QVERIFY(!doc->pair.schedule.has_value());
        QVERIFY(!doc->pair.scheduleError.has_value());
        QCOMPARE(doc->drives.size(), 2);
        // A timer left behind by a drive no longer configured (bd epmw).
        QCOMPARE(doc->orphans.size(), 1);
        QCOMPARE(doc->orphans[0].label, QStringLiteral("gone-3tb"));
        QVERIFY(doc->orphans[0].schedule.has_value());
        QCOMPARE(doc->orphans[0].schedule->unit, QStringLiteral("das-recovery-os-update-gone-3tb.timer"));
        QVERIFY(!doc->orphansError.has_value());

        const DriveView &a = doc->drives[0];
        QCOMPARE(a.label, QStringLiteral("system-recovery-A-2tb"));
        QCOMPARE(a.displayName, QStringLiteral("Drive system-recovery-A-2tb"));
        QCOMPARE(a.serials, QStringList{QStringLiteral("SER-system-recovery-A-2tb")});
        QCOMPARE(a.checkedEpoch, std::optional<qint64>(1791448102));
        QVERIFY(!a.recordError.has_value());
        QVERIFY(a.record.has_value());
        QCOMPARE(a.record->kernel, QStringLiteral("6.17.1-1-cachyos"));
        QCOMPARE(a.record->hostKernel, QStringLiteral("6.17.2-1-cachyos"));
        QCOMPARE(a.record->lastFullUpgrade, QStringLiteral("2026-09-20"));
        QVERIFY(!a.record->packagesRead); // the scenario's package database was not read
        QVERIFY(a.record->btrbk.isEmpty()); // null, not "not installed"
        QCOMPARE(a.record->guestAgent.state, QStringLiteral("read"));
        QCOMPARE(a.record->guestAgent.installed, std::optional<bool>(true));
        QCOMPARE(a.record->guestAgent.enabled, std::optional<bool>(true));
        QVERIFY(a.assessment.has_value());
        QCOMPARE(a.assessment->ageDays, std::optional<qint64>(19));
        QVERIFY(!a.assessment->stale);
        QCOMPARE(a.assessment->warnings.size(), 1);
        QVERIFY(!a.due);
        QCOMPARE(a.verdict, QStringLiteral("may"));
        QVERIFY(a.unattendedPossible);
        QVERIFY(a.unattendedWhy.isEmpty());
        QCOMPARE(a.cleanRuns, std::optional<qint64>(2));
        QVERIFY(!a.cleanRunsError.has_value());
        QCOMPARE(a.history.size(), 2);
        QCOMPARE(a.history[1][QStringLiteral("outcome")].toString(), QStringLiteral("clean"));
        QVERIFY(!a.historyError.has_value());
        QVERIFY(a.schedule.has_value());
        QCOMPARE(a.schedule->state, QStringLiteral("missed"));
        QCOMPARE(a.schedule->unit, QStringLiteral("das-recovery-os-update-system-recovery-A-2tb.timer"));
        QVERIFY(!a.schedule->atEpoch.has_value());
        QVERIFY(a.schedule->mode.isEmpty());
        QVERIFY(!a.schedule->detail.isEmpty());
        QVERIFY(!a.scheduleError.has_value());
        QVERIFY(a.session.has_value());
        QCOMPARE(a.session->by, QStringLiteral("job:job-7"));
        QCOMPARE(a.session->domainState, QStringLiteral("running"));
        QVERIFY(!a.session->sinceEpoch.has_value());
        QVERIFY(!a.session->attended.has_value()); // null in the document
        QVERIFY(!a.sessionError.has_value());

        const DriveView &b = doc->drives[1];
        QCOMPARE(b.label, QStringLiteral("system-recovery-B-2tb"));
        QVERIFY(b.recordError.has_value());
        QVERIFY(b.recordError->contains(QStringLiteral("no record")));
        QVERIFY(!b.record.has_value());
        QVERIFY(!b.assessment.has_value());
        QVERIFY(b.verdict.isEmpty());
        QVERIFY(!b.unattendedPossible);
        QVERIFY(b.unattendedWhy.contains(QStringLiteral("no record")));
        QVERIFY(!b.cleanRuns.has_value());
        QVERIFY(b.cleanRunsError.has_value());
        QVERIFY(b.history.isEmpty());
        QVERIFY(b.historyError.has_value());
        QVERIFY(!b.schedule.has_value());
        QVERIFY(b.scheduleError.has_value());
        QVERIFY(b.scheduleError->contains(QStringLiteral("cannot be read")));
        QVERIFY(!b.session.has_value());
        QVERIFY(b.sessionError.has_value());
    }

    void parseRefusesAnotherSchemaAndAMissingKey()
    {
        QString err;
        QVERIFY(!RecoveryDocument::parse("not json", &err).has_value());
        QVERIFY2(err.contains(QStringLiteral("not JSON")), qPrintable(err));

        const QJsonDocument d = QJsonDocument::fromJson(fixture());
        QJsonObject o = d.object();
        o[QStringLiteral("schema")] = 2;
        QVERIFY(!RecoveryDocument::parse(QJsonDocument(o).toJson(), &err).has_value());
        QVERIFY2(err.contains(QStringLiteral("schema 2")), qPrintable(err));

        o = d.object();
        QJsonArray drives = o[QStringLiteral("drives")].toArray();
        QJsonObject drive = drives[1].toObject();
        drive.remove(QStringLiteral("unattended"));
        drives[1] = drive;
        o[QStringLiteral("drives")] = drives;
        QVERIFY(!RecoveryDocument::parse(QJsonDocument(o).toJson(), &err).has_value());
        QVERIFY2(err.contains(QStringLiteral("drives[1]")) && err.contains(QStringLiteral("unattended")), qPrintable(err));

        // A document without the orphan keys is refused whole, never read
        // as "no orphans".
        o = d.object();
        o.remove(QStringLiteral("orphans"));
        QVERIFY(!RecoveryDocument::parse(QJsonDocument(o).toJson(), &err).has_value());
        QVERIFY2(err.contains(QStringLiteral("orphans")), qPrintable(err));

        o = d.object();
        o.remove(QStringLiteral("pair"));
        QVERIFY(!RecoveryDocument::parse(QJsonDocument(o).toJson(), &err).has_value());
        QVERIFY2(err.contains(QStringLiteral("pair")), qPrintable(err));
    }

    // --- Recovery drives: the enablement rules (spec §4), both ways -------

private:
    struct Scenario {
        RecoveryDocument doc;
        GuiFacts facts;
        DriveView &a() { return doc.drives[0]; }
        DriveView &b() { return doc.drives[1]; }
    };

    // Drive A of the fixture with its running job and its schedule removed:
    // a drive on which everything is allowed. nowEpoch is the fixture's clock.
    static Scenario idleA()
    {
        QString err;
        Scenario s{*RecoveryDocument::parse(fixture(), &err), {}};
        s.a().session.reset();
        s.a().schedule.reset();
        s.facts.nowEpoch = 1791500000;
        s.facts.chosenNow = true;
        s.facts.viewerInstalled = true;
        return s;
    }

private Q_SLOTS:
    void upgradeAttendedNeedsARecordAndNoSession()
    {
        Scenario s = idleA();
        DriveActions a = deriveActions(s.a(), s.doc.pair, s.facts);
        QVERIFY2(a.upgrade.enabled, qPrintable(a.upgrade.why));
        QVERIFY(!a.bannerNeeded);
        QVERIFY(a.upgrade.why.contains(QStringLiteral("attended")));

        Scenario r = idleA();
        r.a().record.reset();
        r.a().recordError = QStringLiteral("the record of system-recovery-A-2tb holds no reading");
        a = deriveActions(r.a(), r.doc.pair, r.facts);
        QVERIFY(!a.upgrade.enabled);
        QCOMPARE(a.upgrade.why, *r.a().recordError);

        Scenario h = idleA();
        h.a().session = SessionView{QStringLiteral("other:recovery-os VM session system-recovery-A-2tb pid 1"), 1791400000, QStringLiteral("running"), std::nullopt};
        a = deriveActions(h.a(), h.doc.pair, h.facts);
        QVERIFY(!a.upgrade.enabled);
        QVERIFY(a.upgrade.why.contains(QStringLiteral("a session holds")));

        Scenario pr = idleA();
        pr.doc.pair.session = SessionView{QStringLiteral("unit:das-recovery-os-update-both.service"), 1791400000, QString(), false};
        a = deriveActions(pr.a(), pr.doc.pair, pr.facts);
        QVERIFY(!a.upgrade.enabled);
        QVERIFY(a.upgrade.why.contains(QStringLiteral("both drives")));

        Scenario j = idleA();
        j.facts.ownJobId = QStringLiteral("job-9");
        a = deriveActions(j.a(), j.doc.pair, j.facts);
        QVERIFY(!a.upgrade.enabled);
        QVERIFY(a.upgrade.why.contains(QStringLiteral("this window")));
    }

    void upgradeUnattendedFollowsTheDocumentsPossible()
    {
        Scenario s = idleA();
        s.facts.unattended = true;
        DriveActions a = deriveActions(s.a(), s.doc.pair, s.facts);
        QVERIFY2(a.upgrade.enabled, qPrintable(a.upgrade.why));
        QVERIFY(a.upgrade.why.contains(QStringLiteral("unattended")));

        s.a().unattendedPossible = false;
        s.a().unattendedWhy = QStringLiteral("the boot record says btrbk will run");
        a = deriveActions(s.a(), s.doc.pair, s.facts);
        QVERIFY(!a.upgrade.enabled);
        QCOMPARE(a.upgrade.why, s.a().unattendedWhy);
    }

    // --- Record (bd DAS-Backup-Manager-5j2x): enabled when the drive's boot
    // record is one a session would refuse, never while anything holds the drive

    void recordIsEnabledOnlyWhenTheRecordIsOneASessionWouldRefuse()
    {
        // Fresh: made after the last session ended, hours old. Nothing to do.
        Scenario s = idleA();
        DriveActions a = deriveActions(s.a(), s.doc.pair, s.facts);
        QVERIFY(!a.record.enabled);
        QVERIFY2(a.record.why.contains(QStringLiteral("current")), qPrintable(a.record.why));

        // Made before the drive's last session ended (the field case): the
        // newest history line ends at, or after, the record's check.
        Scenario after = idleA();
        QJsonObject last = after.a().history.last();
        last[QStringLiteral("end")] = *after.a().checkedEpoch + 10;
        after.a().history.last() = last;
        a = deriveActions(after.a(), after.doc.pair, after.facts);
        QVERIFY2(a.record.enabled, qPrintable(a.record.why));
        QVERIFY2(a.record.why.contains(QStringLiteral("last session")), qPrintable(a.record.why));
        QVERIFY(a.record.why.contains(QStringLiteral("read-only")));

        // Older than the script's 8 days.
        Scenario old = idleA();
        old.facts.nowEpoch = *old.a().checkedEpoch + 9 * 86400;
        a = deriveActions(old.a(), old.doc.pair, old.facts);
        QVERIFY2(a.record.enabled, qPrintable(a.record.why));
        QVERIFY2(a.record.why.contains(QStringLiteral("8 days")), qPrintable(a.record.why));
        old.facts.nowEpoch = *old.a().checkedEpoch + 7 * 86400;
        QVERIFY(!deriveActions(old.a(), old.doc.pair, old.facts).record.enabled);

        // A record dated in the future, past the script's 5 minutes.
        Scenario future = idleA();
        future.facts.nowEpoch = *future.a().checkedEpoch - 600;
        a = deriveActions(future.a(), future.doc.pair, future.facts);
        QVERIFY2(a.record.enabled && a.record.why.contains(QStringLiteral("future")), qPrintable(a.record.why));

        // No record of the drive at all: recording makes one.
        Scenario none = idleA();
        none.a().record.reset();
        none.a().checkedEpoch.reset();
        none.a().recordError = QStringLiteral("no record of system-recovery-A-2tb");
        a = deriveActions(none.a(), none.doc.pair, none.facts);
        QVERIFY2(a.record.enabled, qPrintable(a.record.why));

        // A history that cannot be read hides the last session: only the age
        // can be judged, and a fresh record stays "current", never guessed.
        Scenario blind = idleA();
        blind.a().history.clear();
        blind.a().historyError = QStringLiteral("history cannot be read: line 3 is not JSON");
        QVERIFY(!deriveActions(blind.a(), blind.doc.pair, blind.facts).record.enabled);
        // A session that ended with no end time (crashed) is not a time.
        Scenario open = idleA();
        QJsonObject running = open.a().history.last();
        running[QStringLiteral("end")] = QJsonValue::Null;
        open.a().history.last() = running;
        QVERIFY(!deriveActions(open.a(), open.doc.pair, open.facts).record.enabled);
    }

    void recordIsRefusedWhileAnythingHoldsTheDriveWithTheReasonInItsTooltip()
    {
        const auto stale = [](Scenario &s) {
            s.facts.nowEpoch = *s.a().checkedEpoch + 9 * 86400;
        };
        Scenario h = idleA();
        stale(h);
        h.a().session = SessionView{QStringLiteral("other:recovery-os VM session system-recovery-A-2tb pid 1"), 1791400000, QStringLiteral("running"), std::nullopt};
        DriveActions a = deriveActions(h.a(), h.doc.pair, h.facts);
        QVERIFY(!a.record.enabled);
        QVERIFY(a.record.why.contains(QStringLiteral("a session holds")));

        Scenario o = idleA(); // another drive's session: one maintenance lock serves them all
        stale(o);
        o.b().sessionError.reset();
        QVERIFY(deriveActions(o.a(), o.doc, o.facts).record.enabled); // B idle: only A's own record matters
        o.b().session = SessionView{QStringLiteral("job:job-3"), 1791400000, QStringLiteral("running"), std::nullopt};
        a = deriveActions(o.a(), o.doc, o.facts);
        QVERIFY(!a.record.enabled);
        QVERIFY(a.record.why.contains(QStringLiteral("a session holds")));

        Scenario pr = idleA();
        stale(pr);
        pr.doc.pair.session = SessionView{QStringLiteral("unit:das-recovery-os-update-both.service"), 1791400000, QString(), false};
        a = deriveActions(pr.a(), pr.doc.pair, pr.facts);
        QVERIFY(!a.record.enabled);
        QVERIFY(a.record.why.contains(QStringLiteral("both drives")));

        Scenario e = idleA();
        stale(e);
        e.a().sessionError = QStringLiteral("the unit cannot be read");
        a = deriveActions(e.a(), e.doc.pair, e.facts);
        QVERIFY(!a.record.enabled);
        QCOMPARE(a.record.why, *e.a().sessionError);

        // This window's own session job, and its own record job.
        Scenario j = idleA();
        stale(j);
        j.facts.ownJobId = QStringLiteral("job-9");
        QVERIFY(!deriveActions(j.a(), j.doc.pair, j.facts).record.enabled);
        Scenario r = idleA();
        stale(r);
        r.facts.ownRecordJobId = QStringLiteral("job-10");
        a = deriveActions(r.a(), r.doc.pair, r.facts);
        QVERIFY(!a.record.enabled);
        QVERIFY2(a.record.why.contains(QStringLiteral("this window")), qPrintable(a.record.why));
        // ... which also keeps an Upgrade away (the helper would refuse it).
        QVERIFY(!a.upgrade.enabled);
    }

    void aRefusalForAStaleRecordIsRecognisedAndPointsAtTheRecordButton()
    {
        // The script's own refusals, as a failed session job carries them.
        const QString after = QStringLiteral(
            "[system-recovery-B-2tb] REFUSED: the record was made before this drive's last VM session ended (2026-11-08 17:35:35 UTC): the OS may have "
            "changed in it (the record was checked 2026-11-08 10:08:00 UTC, 1 day ago) -- let the next backup run, with "
            "this drive attached, record it again, or record it now, without a backup: sudo btrdasd recovery-os record system-recovery-B-2tb");
        QVERIFY(sessionRefusedForRecord(after));
        const QString words = recordRefusalWords(after);
        QVERIFY2(words.contains(QStringLiteral("Record")), qPrintable(words));
        QVERIFY2(words.contains(QStringLiteral("sudo btrdasd recovery-os record system-recovery-B-2tb")), qPrintable(words));
        QVERIFY(words.contains(after)); // the script's reasons are kept whole

        QVERIFY(sessionRefusedForRecord(QStringLiteral(
            "[a] REFUSED: no boot record: /var/lib/das-backup/recovery-os.json does not exist -- (sudo btrdasd recovery-os record a), then start again")));
        // Other failures are not about the record.
        QVERIFY(!sessionRefusedForRecord(QStringLiteral("exit 7 at upgrade")));
        QVERIFY(!sessionRefusedForRecord(QStringLiteral("a session is already running as job job-3")));
        QVERIFY(!sessionRefusedForRecord(QString()));
    }

    void theBannerIsNeededForAttendedOnAWillRecordOnly()
    {
        Scenario s = idleA();
        s.a().verdict = QStringLiteral("will");
        DriveActions a = deriveActions(s.a(), s.doc.pair, s.facts);
        QVERIFY(a.upgrade.enabled);
        QVERIFY(a.bannerNeeded);
        s.facts.unattended = true;
        s.a().unattendedPossible = false;
        s.a().unattendedWhy = QStringLiteral("the boot record says btrbk will run");
        a = deriveActions(s.a(), s.doc.pair, s.facts);
        QVERIFY(!a.upgrade.enabled);
        QVERIFY(!a.bannerNeeded);
        s.facts.unattended = false;
        s.a().verdict = QStringLiteral("may");
        QVERIFY(!deriveActions(s.a(), s.doc.pair, s.facts).bannerNeeded);
    }

    void scheduleNeedsATimeTwoMinutesAhead()
    {
        Scenario s = idleA();
        s.facts.unattended = true;
        DriveActions a = deriveActions(s.a(), s.doc.pair, s.facts);
        QVERIFY(!a.schedule.enabled); // Now is ticked
        QVERIFY(a.schedule.why.contains(QStringLiteral("untick Now")));

        s.facts.chosenNow = false;
        s.facts.chosenEpoch = s.facts.nowEpoch + ScheduleMinLeadSeconds - 1;
        a = deriveActions(s.a(), s.doc.pair, s.facts);
        QVERIFY(!a.schedule.enabled);
        QVERIFY(a.schedule.why.contains(QStringLiteral("2 minutes")));

        s.facts.chosenEpoch = s.facts.nowEpoch - 3600;
        QVERIFY(!deriveActions(s.a(), s.doc.pair, s.facts).schedule.enabled);

        s.facts.chosenEpoch = s.facts.nowEpoch + ScheduleMinLeadSeconds;
        a = deriveActions(s.a(), s.doc.pair, s.facts);
        QVERIFY2(a.schedule.enabled, qPrintable(a.schedule.why));

        // A running session does not block scheduling; the attended radio does not either
        s.a().session = SessionView{QStringLiteral("other:x"), std::nullopt, QString(), std::nullopt};
        s.facts.unattended = false;
        QVERIFY(deriveActions(s.a(), s.doc.pair, s.facts).schedule.enabled);

        s.a().unattendedPossible = false;
        s.a().unattendedWhy = QStringLiteral("no guest agent");
        a = deriveActions(s.a(), s.doc.pair, s.facts);
        QVERIFY(!a.schedule.enabled);
        QCOMPARE(a.schedule.why, s.a().unattendedWhy);
    }

    void clearScheduleNeedsAPendingOrMissedOne()
    {
        Scenario s = idleA();
        QVERIFY(!deriveActions(s.a(), s.doc.pair, s.facts).clearSchedule.enabled);
        s.a().schedule = ScheduleView{QStringLiteral("u.timer"), 1791600000, QString(), QStringLiteral("pending"), QString()};
        QVERIFY(deriveActions(s.a(), s.doc.pair, s.facts).clearSchedule.enabled);
        s.a().schedule->state = QStringLiteral("missed");
        QVERIFY(deriveActions(s.a(), s.doc.pair, s.facts).clearSchedule.enabled);
        s.a().schedule->state = QStringLiteral("fired");
        QVERIFY(!deriveActions(s.a(), s.doc.pair, s.facts).clearSchedule.enabled);
        s.a().schedule->state = QStringLiteral("running");
        QVERIFY(!deriveActions(s.a(), s.doc.pair, s.facts).clearSchedule.enabled);
    }

    void consoleNeedsAnAttendedSessionThisWindowKnows()
    {
        Scenario s = idleA();
        QVERIFY(!deriveActions(s.a(), s.doc.pair, s.facts).console.enabled);

        s.a().session = SessionView{QStringLiteral("other:x"), std::nullopt, QStringLiteral("running"), true};
        QVERIFY(deriveActions(s.a(), s.doc.pair, s.facts).console.enabled);
        s.a().session->domainState = QStringLiteral("shut off");
        QVERIFY(!deriveActions(s.a(), s.doc.pair, s.facts).console.enabled);

        // A job session: attended is null; only this window's attended job qualifies
        s.a().session = SessionView{QStringLiteral("job:job-7"), std::nullopt, QStringLiteral("running"), std::nullopt};
        DriveActions a = deriveActions(s.a(), s.doc.pair, s.facts);
        QVERIFY(!a.console.enabled);
        QVERIFY(a.console.why.contains(QStringLiteral("cannot tell")));
        s.facts.ownJobId = QStringLiteral("job-7");
        s.facts.ownJobAttended = false;
        QVERIFY(!deriveActions(s.a(), s.doc.pair, s.facts).console.enabled);
        s.facts.ownJobAttended = true;
        QVERIFY(deriveActions(s.a(), s.doc.pair, s.facts).console.enabled);

        // This window's attended session ended "kept" (a cancel): its job is
        // over and the holder now holds the session, attended unknown; the
        // window still knows it started it attended (bd uk3v.10, seen live
        // 2026-11-21: greyed while the words said to open the console).
        s.facts.ownJobId.clear();
        s.a().session = SessionView{QStringLiteral("other:recovery-os VM session holder"), std::nullopt,
                                    QStringLiteral("running"), std::nullopt};
        QVERIFY(deriveActions(s.a(), s.doc.pair, s.facts).console.why.contains(QStringLiteral("cannot tell")));
        s.facts.keptOwnLabels = {s.a().label};
        s.facts.keptOwnAttended = true;
        QVERIFY(deriveActions(s.a(), s.doc.pair, s.facts).console.enabled);
        s.facts.keptOwnAttended = false;
        QVERIFY(!deriveActions(s.a(), s.doc.pair, s.facts).console.enabled);
        s.facts.keptOwnAttended = true;
        s.facts.keptOwnLabels = {QStringLiteral("some-other-drive")};
        QVERIFY(!deriveActions(s.a(), s.doc.pair, s.facts).console.enabled);
        s.facts.keptOwnLabels.clear();
        s.facts.ownJobId = QStringLiteral("job-7");
        s.a().session = SessionView{QStringLiteral("job:job-7"), std::nullopt, QStringLiteral("running"), std::nullopt};

        // The viewer missing keeps the button enabled (the click shows the path)
        s.facts.viewerInstalled = false;
        a = deriveActions(s.a(), s.doc.pair, s.facts);
        QVERIFY(a.console.enabled);
        QVERIFY(a.console.why.contains(QStringLiteral("tigervnc")));
    }

    void endSessionIsForAHolderThatIsNeitherAJobNorAUnit()
    {
        Scenario s = idleA();
        QVERIFY(!deriveActions(s.a(), s.doc.pair, s.facts).endSession.enabled);
        s.a().session = SessionView{QStringLiteral("other:recovery-os VM session system-recovery-A-2tb pid 1"), std::nullopt, QString(), std::nullopt};
        QVERIFY(deriveActions(s.a(), s.doc.pair, s.facts).endSession.enabled);
        s.a().session->by = QStringLiteral("job:job-7");
        DriveActions a = deriveActions(s.a(), s.doc.pair, s.facts);
        QVERIFY(!a.endSession.enabled);
        QVERIFY(a.endSession.why.contains(QStringLiteral("Cancel")));
        s.a().session->by = QStringLiteral("unit:das-recovery-os-update-system-recovery-A-2tb.service");
        QVERIFY(!deriveActions(s.a(), s.doc.pair, s.facts).endSession.enabled);
    }

    void anErrorInAPartDisablesWhatDependsOnIt()
    {
        Scenario s = idleA();
        s.a().sessionError = QStringLiteral("das-recovery-os-update-both.service cannot be read: boom");
        s.a().session = SessionView{QStringLiteral("other:x"), std::nullopt, QStringLiteral("running"), true};
        DriveActions a = deriveActions(s.a(), s.doc.pair, s.facts);
        QVERIFY(!a.upgrade.enabled);
        QCOMPARE(a.upgrade.why, *s.a().sessionError);
        QVERIFY(!a.console.enabled);
        QCOMPARE(a.console.why, *s.a().sessionError);
        QVERIFY(!a.endSession.enabled);
        QCOMPARE(a.endSession.why, *s.a().sessionError);

        Scenario t = idleA();
        t.a().scheduleError = QStringLiteral("x.timer cannot be read: boom");
        t.a().schedule = ScheduleView{QStringLiteral("x.timer"), std::nullopt, QString(), QStringLiteral("pending"), QString()};
        t.facts.unattended = true;
        t.facts.chosenNow = false;
        t.facts.chosenEpoch = t.facts.nowEpoch + 600;
        a = deriveActions(t.a(), t.doc.pair, t.facts);
        QVERIFY(!a.schedule.enabled);
        QCOMPARE(a.schedule.why, *t.a().scheduleError);
        QVERIFY(!a.clearSchedule.enabled);

        // The pair's session error blocks the drive's upgrade too
        Scenario u = idleA();
        u.doc.pair.sessionError = QStringLiteral("pair boom");
        QVERIFY(!deriveActions(u.a(), u.doc.pair, u.facts).upgrade.enabled);
    }

    void pairActionsNeedBothDrivesAndNoPairError()
    {
        Scenario s = idleA();
        s.facts.unattended = true;
        // Drive B of the fixture is all errors: the pair is refused with B's reason
        PairActions p = derivePairActions(s.doc, s.facts);
        QVERIFY(!p.upgrade.enabled);
        QVERIFY(p.upgrade.why.contains(QStringLiteral("system-recovery-B-2tb")));
        QCOMPARE(p.modeDefault, QStringLiteral("sequential"));

        // Make B a copy of A: allowed
        s.b() = s.a();
        s.b().label = QStringLiteral("system-recovery-B-2tb");
        p = derivePairActions(s.doc, s.facts);
        QVERIFY2(p.upgrade.enabled, qPrintable(p.upgrade.why));
        s.facts.chosenNow = false;
        s.facts.chosenEpoch = s.facts.nowEpoch + 600;
        QVERIFY(derivePairActions(s.doc, s.facts).schedule.enabled);

        s.doc.pair.scheduleError = QStringLiteral("both boom");
        p = derivePairActions(s.doc, s.facts);
        QVERIFY(!p.schedule.enabled);
        QCOMPARE(p.schedule.why, *s.doc.pair.scheduleError);

        // One drive only: no pair
        s.doc.drives.removeLast();
        QVERIFY(!derivePairActions(s.doc, s.facts).upgrade.enabled);
    }

    void wordsForTheCards()
    {
        QCOMPARE(ageWords(std::nullopt, 100), QStringLiteral("unknown"));
        QCOMPARE(ageWords(1791500000 - 3 * 86400, 1791500000), QStringLiteral("3 days ago"));
        QCOMPARE(ageWords(1791500000 - 3600, 1791500000), QStringLiteral("today"));
        QCOMPARE(ageWords(1791500000 - 86400, 1791500000), QStringLiteral("1 day ago"));
        QCOMPARE(verdictWords(QStringLiteral("will")), QStringLiteral("will run btrbk at boot"));
        QCOMPARE(verdictWords(QString()), QStringLiteral("unknown"));
        QCOMPARE(sessionWords(SessionView{QStringLiteral("job:job-7"), std::nullopt, QStringLiteral("running"), std::nullopt}, 0),
                 QStringLiteral("running as helper job job-7 (VM running)"));
        QCOMPARE(sessionWords(SessionView{QStringLiteral("unit:x.service"), 1791500000 - 600, QString(), false}, 1791500000),
                 QStringLiteral("running as scheduled unit x.service since 10 minutes ago, unattended (VM state unknown)"));
        QCOMPARE(scheduleWords(ScheduleView{QStringLiteral("u"), std::nullopt, QString(), QStringLiteral("missed"), QStringLiteral("The time passed.")}),
                 QStringLiteral("missed: The time passed."));
    }

    // --- Recovery drives: the panel binds the rules (spec §3.2, §5) ---------

private:
    struct RecoveryParts {
        QPushButton *upgrade, *schedule, *clear, *console, *end, *record;
        QComboBox *selector;
        QRadioButton *attended, *unattended;
        QCheckBox *now;
        QDateTimeEdit *when;
        bool ok() const
        {
            return upgrade && schedule && clear && console && end && record && selector && attended && unattended && now && when;
        }
    };

    static RecoveryParts recoveryPartsOf(QWidget &w)
    {
        return {w.findChild<QPushButton *>(QStringLiteral("upgrade")),
                w.findChild<QPushButton *>(QStringLiteral("schedule")),
                w.findChild<QPushButton *>(QStringLiteral("clearSchedule")),
                w.findChild<QPushButton *>(QStringLiteral("console")),
                w.findChild<QPushButton *>(QStringLiteral("endSession")),
                w.findChild<QPushButton *>(QStringLiteral("record")),
                w.findChild<QComboBox *>(QStringLiteral("selector")),
                w.findChild<QRadioButton *>(QStringLiteral("attended")),
                w.findChild<QRadioButton *>(QStringLiteral("unattended")),
                w.findChild<QCheckBox *>(QStringLiteral("now")),
                w.findChild<QDateTimeEdit *>(QStringLiteral("when"))};
    }

    // The fixture with drive A idle (no session) and drive B a copy of A under
    // its own label, each then edited by the caller.
    static QByteArray twoIdleDrives(const std::function<void(QJsonObject &a, QJsonObject &b)> &edit)
    {
        const QJsonDocument d = QJsonDocument::fromJson(fixture());
        QJsonObject o = d.object();
        QJsonArray drives = o[QStringLiteral("drives")].toArray();
        QJsonObject a = drives[0].toObject();
        a[QStringLiteral("session")] = QJsonValue::Null;
        QJsonObject b = a;
        b[QStringLiteral("label")] = QStringLiteral("system-recovery-B-2tb");
        b[QStringLiteral("display_name")] = QStringLiteral("Drive system-recovery-B-2tb");
        edit(a, b);
        drives[0] = a;
        drives[1] = b;
        o[QStringLiteral("drives")] = drives;
        return QJsonDocument(o).toJson();
    }

    // Two idle, readable drives (the fixture's drive B has an unreadable
    // session, which rightly blocks a session on A too), then Upgrade
    // clicked: the panel now awaits jobStarted for a session of its own.
    static void requestSession(RecoveryPanel &panel, const RecoveryParts &p)
    {
        panel.applyDocument(twoIdleDrives([](QJsonObject &, QJsonObject &) {}));
        p.selector->setCurrentIndex(0);
        p.attended->setChecked(true);
        QVERIFY(p.upgrade->isEnabled());
        p.upgrade->click(); // verdict "may": no banner dialog
        QVERIFY(!p.upgrade->isEnabled());
    }

private Q_SLOTS:
    void recoveryPanelConstructsWithoutAHelperAndDisablesEverything()
    {
        DBusClient client;
        RecoveryPanel panel(&client);
        const RecoveryParts p = recoveryPartsOf(panel);
        QVERIFY(p.ok());
        for (QPushButton *b : {p.upgrade, p.schedule, p.clear, p.console, p.end, p.record}) {
            QVERIFY(!b->isEnabled());
            QVERIFY(!b->toolTip().isEmpty());
        }
    }

    void recoveryPanelBindsTheDocument()
    {
        DBusClient client;
        RecoveryPanel panel(&client);
        panel.applyDocument(fixture());
        const RecoveryParts p = recoveryPartsOf(panel);
        QVERIFY(p.ok());
        QCOMPARE(p.selector->count(), 3); // A, B, both
        QCOMPARE(p.selector->itemText(2), QStringLiteral("Both drives"));
        QVERIFY(p.attended->isChecked());
        QVERIFY(p.now->isChecked());
        QVERIFY(!p.when->isEnabled());

        // Drive A has a running job and a missed schedule in the fixture
        p.selector->setCurrentIndex(0);
        QVERIFY(!p.upgrade->isEnabled());
        QVERIFY(p.upgrade->toolTip().contains(QStringLiteral("a session holds")));
        QVERIFY(p.clear->isEnabled());
        QVERIFY(!p.end->isEnabled());
        QVERIFY(p.end->toolTip().contains(QStringLiteral("Cancel")));

        // Drive B is all errors
        p.selector->setCurrentIndex(1);
        QVERIFY(!p.upgrade->isEnabled());
        QVERIFY(p.upgrade->toolTip().contains(QStringLiteral("no record")));
        QVERIFY(!p.clear->isEnabled());

        // The cards show every error in its place
        bool sawError = false;
        const auto labels = panel.findChildren<QLabel *>();
        for (QLabel *l : labels)
            if (l->text().contains(QStringLiteral("cannot be read")))
                sawError = true;
        QVERIFY(sawError);
    }

    // The panel is shown before its first document, as in the window: the
    // selector must still grow to the longest name and keep it, or the row
    // squeezes it and its popup elides the serials.
    void recoveryPanelSelectorFitsTheLongestDriveName()
    {
        DBusClient client;
        RecoveryPanel panel(&client);
        panel.show();
        QCoreApplication::processEvents();
        panel.applyDocument(twoIdleDrives([](QJsonObject &a, QJsonObject &b) {
            a[QStringLiteral("display_name")] = QStringLiteral("2TB Recovery A (Bay 1, SERIAL04)");
            b[QStringLiteral("display_name")] = QStringLiteral("2TB Recovery B (Bay 4, SERIAL02)");
        }));
        QCoreApplication::processEvents();
        const RecoveryParts p = recoveryPartsOf(panel);
        QVERIFY(p.ok());
        int longest = 0;
        for (int i = 0; i < p.selector->count(); ++i)
            longest = std::max(longest, p.selector->fontMetrics().horizontalAdvance(p.selector->itemText(i)));
        // A narrow window: the row gives up its slack, never the names.
        panel.resize(200, panel.height());
        QCoreApplication::processEvents();
        QVERIFY2(p.selector->width() > longest,
                 qPrintable(QStringLiteral("selector %1 px, longest name %2 px").arg(p.selector->width()).arg(longest)));
    }

    void panelShowsTheParseErrorAndDisablesEverything()
    {
        DBusClient client;
        RecoveryPanel panel(&client);
        panel.applyDocument(fixture());
        panel.applyDocument("{\"schema\": 2}");
        QVERIFY2(panel.statusLine().contains(QStringLiteral("schema 2")), qPrintable(panel.statusLine()));
        const RecoveryParts p = recoveryPartsOf(panel);
        for (QPushButton *b : {p.upgrade, p.schedule, p.clear, p.console, p.end, p.record})
            QVERIFY(!b->isEnabled());
        // A good document afterwards recovers it
        panel.applyDocument(fixture());
        QVERIFY(!panel.statusLine().contains(QStringLiteral("schema 2")));
        p.selector->setCurrentIndex(0);
        QVERIFY(p.clear->isEnabled());
    }

    void aWarnedSessionNeedsALookAFailedOneFailed()
    {
        DBusClient client; // unavailable: a click reaches no helper, but the request is remembered
        RecoveryPanel panel(&client);
        const RecoveryParts p = recoveryPartsOf(panel);
        QVERIFY(p.ok());

        requestSession(panel, p);
        QVERIFY(!p.upgrade->isEnabled());
        panel.onJobStarted(QStringLiteral("job-1"), QStringLiteral("Recovery OS session"));
        panel.onJobFinished(QStringLiteral("job-1"), false, QStringLiteral("warnings: the guard was not confirmed on a no record"));
        QVERIFY2(panel.statusLine().startsWith(QStringLiteral("Needs a look")), qPrintable(panel.statusLine()));

        requestSession(panel, p);
        QVERIFY(!p.upgrade->isEnabled());
        panel.onJobStarted(QStringLiteral("job-2"), QStringLiteral("Recovery OS session"));
        panel.onJobFinished(QStringLiteral("job-2"), false, QStringLiteral("exit 7 at upgrade"));
        QVERIFY2(panel.statusLine().startsWith(QStringLiteral("Failed")), qPrintable(panel.statusLine()));

        requestSession(panel, p);
        QVERIFY(!p.upgrade->isEnabled());
        panel.onJobStarted(QStringLiteral("job-3"), QStringLiteral("Recovery OS session"));
        panel.onJobFinished(QStringLiteral("job-3"), true, QStringLiteral("clean"));
        QVERIFY2(panel.statusLine().startsWith(QStringLiteral("Done")), qPrintable(panel.statusLine()));

        // Another operation's job, and a session job nothing here requested,
        // are not this panel's
        panel.onJobStarted(QStringLiteral("job-4"), QStringLiteral("BackupRun"));
        QVERIFY(panel.facts().ownJobId.isEmpty());
        panel.onJobStarted(QStringLiteral("job-6"), QStringLiteral("Recovery OS session"));
        QVERIFY(panel.facts().ownJobId.isEmpty());
    }

    // The document of two idle drives, drive A's record made before its last
    // session ended (the 2026-11-08 field case).
    static QByteArray recordStaleOnA()
    {
        return twoIdleDrives([](QJsonObject &a, QJsonObject &) {
            QJsonArray history = a[QStringLiteral("history")].toArray();
            QJsonObject last = history.last().toObject();
            last[QStringLiteral("end")] = a[QStringLiteral("checked_epoch")].toInteger() + 10;
            history[history.size() - 1] = last;
            a[QStringLiteral("history")] = history;
        });
    }

    void theRecordButtonFollowsTheRuleAndAlwaysSaysWhy()
    {
        DBusClient client;
        RecoveryPanel panel(&client);
        const RecoveryParts p = recoveryPartsOf(panel);
        QVERIFY(p.ok());
        QVERIFY(!p.record->isEnabled());
        QVERIFY(!p.record->toolTip().isEmpty());
        QCOMPARE(p.record->text(), QStringLiteral("Record"));

        panel.applyDocument(recordStaleOnA());
        p.selector->setCurrentIndex(0);
        QVERIFY2(p.record->isEnabled(), qPrintable(p.record->toolTip()));
        QVERIFY(p.record->toolTip().startsWith(QStringLiteral("<qt>")));
        QVERIFY(p.record->toolTip().contains(QStringLiteral("last session")));
        // Both drives: one drive's record at a time, and it says so.
        p.selector->setCurrentIndex(2);
        QVERIFY(!p.record->isEnabled());
        QVERIFY(p.record->toolTip().contains(QStringLiteral("one drive")));
        // A drive whose session is running: disabled, and the tooltip says why.
        panel.applyDocument(fixture());
        p.selector->setCurrentIndex(0);
        QVERIFY(!p.record->isEnabled());
        QVERIFY2(p.record->toolTip().contains(QStringLiteral("a session holds")), qPrintable(p.record->toolTip()));
    }

    void aRecordClickIsAwaitedAndAnUnreachableHelperEndsTheRequest()
    {
        DBusClient client; // unavailable: the call is dropped and the request must not stick
        RecoveryPanel panel(&client);
        const RecoveryParts p = recoveryPartsOf(panel);
        QVERIFY(p.ok());
        panel.applyDocument(recordStaleOnA());
        p.selector->setCurrentIndex(0);
        QVERIFY(p.record->isEnabled());
        p.record->click();
        QVERIFY2(!p.record->isEnabled(), "the click is awaited, a second one is not allowed");
        QVERIFY(!p.upgrade->isEnabled());
        QCoreApplication::processEvents(); // callDropped arrives, queued
        QVERIFY2(p.record->isEnabled(), qPrintable(p.record->toolTip()));
    }

    void aRecordJobOfThisWindowIsTrackedAndItsOutcomeIsSaid()
    {
        DBusClient client;
        RecoveryPanel panel(&client);
        const RecoveryParts p = recoveryPartsOf(panel);
        panel.applyDocument(recordStaleOnA());
        p.selector->setCurrentIndex(0);
        p.record->click();
        panel.onJobStarted(QStringLiteral("job-21"), QStringLiteral("Recovery OS record"));
        QCOMPARE(panel.facts().ownRecordJobId, QStringLiteral("job-21"));
        QVERIFY(!p.record->isEnabled());
        QVERIFY(!p.upgrade->isEnabled());
        panel.onJobFinished(QStringLiteral("job-21"), true, QStringLiteral("Recovery OS: OK  (all good)"));
        QVERIFY(panel.facts().ownRecordJobId.isEmpty());
        QVERIFY2(panel.statusLine().startsWith(QStringLiteral("Recorded")), qPrintable(panel.statusLine()));

        p.record->click();
        panel.onJobStarted(QStringLiteral("job-22"), QStringLiteral("Recovery OS record"));
        panel.onJobFinished(QStringLiteral("job-22"), false, QStringLiteral("Deferred: a backup is running; nothing was mounted"));
        // A deferral changed nothing: "Not started", not a failure (bd 3gzs.5 item 4)
        QVERIFY2(panel.statusLine().startsWith(QStringLiteral("Not started")), qPrintable(panel.statusLine()));
        QVERIFY(panel.statusLine().contains(QStringLiteral("a backup is running")));
        p.record->click();
        panel.onJobStarted(QStringLiteral("job-24"), QStringLiteral("Recovery OS record"));
        panel.onJobFinished(QStringLiteral("job-24"), false, QStringLiteral("could not take the locks: boom"));
        QVERIFY2(panel.statusLine().startsWith(QStringLiteral("Recording failed")), qPrintable(panel.statusLine()));

        // A record job nothing here asked for is not this panel's.
        panel.onJobStarted(QStringLiteral("job-23"), QStringLiteral("Recovery OS record"));
        QVERIFY(panel.facts().ownRecordJobId.isEmpty());
    }

    // --- GUI polish (bd v173, 3gzs.5) ----------------------------------------

    void endSessionIsEnabledOnlyForAHolderNamedOther()
    {
        Scenario s = idleA();
        for (const char *by : {"", "weird:x", "holder pid 1", "OTHER:x", "other"}) {
            s.a().session = SessionView{QString::fromLatin1(by), std::nullopt, QString(), std::nullopt};
            const DriveActions a = deriveActions(s.a(), s.doc.pair, s.facts);
            QVERIFY2(!a.endSession.enabled, by);
            QVERIFY2(!a.endSession.why.isEmpty(), by);
        }
        s.a().session = SessionView{QStringLiteral("other:x"), std::nullopt, QString(), std::nullopt};
        QVERIFY(deriveActions(s.a(), s.doc.pair, s.facts).endSession.enabled);
    }

    void aScheduledSessionConsoleRefusalSaysUnattended()
    {
        Scenario s = idleA();
        s.a().session = SessionView{QStringLiteral("unit:das-recovery-os-update-x.service"), std::nullopt,
                                    QStringLiteral("running"), std::nullopt};
        const DriveActions a = deriveActions(s.a(), s.doc.pair, s.facts);
        QVERIFY(!a.console.enabled);
        QVERIFY2(a.console.why.contains(QStringLiteral("unattended")), qPrintable(a.console.why));
        QVERIFY2(!a.console.why.contains(QStringLiteral("cannot tell")), qPrintable(a.console.why));
    }

    void aDocumentWithNoDrivesDisablesEveryAction()
    {
        DBusClient client;
        RecoveryPanel panel(&client);
        const RecoveryParts p = recoveryPartsOf(panel);
        panel.applyDocument(recordStaleOnA());
        p.selector->setCurrentIndex(0);
        QVERIFY(p.record->isEnabled());
        QJsonObject o = QJsonDocument::fromJson(recordStaleOnA()).object();
        o[QStringLiteral("drives")] = QJsonArray();
        panel.applyDocument(QJsonDocument(o).toJson());
        for (QPushButton *b : {p.upgrade, p.schedule, p.clear, p.console, p.end, p.record})
            QVERIFY2(!b->isEnabled(), qPrintable(b->objectName()));
    }

    // bd DAS-Backup-Manager-3gzs.12: the deciding line first behind its status
    // word, the rest listed, a long list cut to a count, the whole text kept.
    void aJobsFailureIsOneDecidingLineAndAShortListNotAWallOfText()
    {
        QStringList parts;
        parts << QStringLiteral("stderr: unit list a1 a2 a3") << QStringLiteral("stderr: more routine output");
        parts << QStringLiteral("stopped at upgrade (exit 7): the VM did not shut down");
        for (int i = 0; i < 7; ++i)
            parts << QStringLiteral("stderr: <routine %1>").arg(i);
        const QString summary = parts.join(QStringLiteral("; "));
        const OutcomeText out = OutcomeText::make(QStringLiteral("FAILED"), summary);
        // The deciding line is the one naming the stop, not the first segment.
        QVERIFY2(out.html.startsWith(QStringLiteral(
                     "<p><b style=\"color:#cc0000\">FAILED</b>&nbsp; stopped at upgrade (exit 7): the VM did not shut down</p>")),
                 qPrintable(out.html));
        // Five of the nine others are listed; the rest is a count.
        QCOMPARE(out.html.count(QStringLiteral("<li>")), int(OutcomeText::ShownSegments));
        QVERIFY2(out.html.contains(QStringLiteral("and 4 more")), qPrintable(out.html));
        // Nothing lost: the whole text, and no markup from the job's own text.
        QCOMPARE(out.plain, summary);
        QVERIFY(!out.html.contains(QStringLiteral("<routine")));
        QVERIFY(out.html.contains(QStringLiteral("&lt;routine 0&gt;")));
        // A short failure has no list and no count.
        const OutcomeText one = OutcomeText::make(QStringLiteral("FAILED"), QStringLiteral("exit 1"));
        QCOMPARE(one.html, QStringLiteral("<p><b style=\"color:#cc0000\">FAILED</b>&nbsp; exit 1</p>"));
        // The caller's lead wins, and the segment it came from is not listed again.
        const OutcomeText led = OutcomeText::make(QStringLiteral("REFUSED"), QStringLiteral("x: REFUSED: why; y"),
                                                  QStringLiteral("why"), QStringLiteral("Do this."));
        QVERIFY2(led.html.contains(QStringLiteral("&nbsp; why</p><p>Do this.</p><ul style=\"margin-top:0\"><li>y</li>")),
                 qPrintable(led.html));
    }

    void theRecoveryPanelShowsAFailureAsAStatusWordThenItsReasonAndKeepsThePlainLine()
    {
        DBusClient client;
        RecoveryPanel panel(&client);
        const RecoveryParts p = recoveryPartsOf(panel);
        QVERIFY(p.ok());
        requestSession(panel, p);
        panel.onJobStarted(QStringLiteral("job-1"), QStringLiteral("Recovery OS session"));
        panel.onJobFinished(QStringLiteral("job-1"), false, QStringLiteral("stopped at upgrade (exit 7): x; stderr: y"));
        QLabel *line = panel.findChild<QLabel *>(QStringLiteral("statusLine"));
        QVERIFY(line);
        QCOMPARE(line->textFormat(), Qt::RichText);
        QVERIFY2(line->text().startsWith(QStringLiteral("<p><b style=\"color:#cc0000\">FAILED</b>&nbsp; stopped at upgrade (exit 7): x</p>")),
                 qPrintable(line->text()));
        // The plain line is what it always was.
        QVERIFY2(panel.statusLine().startsWith(QStringLiteral("Failed: stopped at upgrade (exit 7): x")),
                 qPrintable(panel.statusLine()));
        // A later plain message is shown as typed again, never as markup.
        requestSession(panel, p);
        panel.onJobStarted(QStringLiteral("job-2"), QStringLiteral("Recovery OS session"));
        panel.onJobFinished(QStringLiteral("job-2"), true, QStringLiteral("all done <b>x</b>"));
        QCOMPARE(line->textFormat(), Qt::PlainText);
        QVERIFY2(line->text().contains(QStringLiteral("<b>x</b>")), qPrintable(line->text()));
    }

    void theStatusLineIsPlainText()
    {
        DBusClient client;
        RecoveryPanel panel(&client);
        QLabel *line = panel.findChild<QLabel *>(QStringLiteral("statusLine"));
        QVERIFY(line);
        QCOMPARE(line->textFormat(), Qt::PlainText);
        ProgressPanel progress(&client);
        QLabel *stage = progress.findChild<QLabel *>(QStringLiteral("stageLabel"));
        QVERIFY(stage);
        QCOMPARE(stage->textFormat(), Qt::PlainText);
    }

    void aOneDayAssessmentAgeIsSingular()
    {
        DBusClient client;
        RecoveryPanel panel(&client);
        QJsonObject o = QJsonDocument::fromJson(fixture()).object();
        QJsonArray drives = o[QStringLiteral("drives")].toArray();
        QJsonObject a = drives[0].toObject();
        QJsonObject as = a[QStringLiteral("assessment")].toObject();
        as[QStringLiteral("age_days")] = 1;
        a[QStringLiteral("assessment")] = as;
        drives[0] = a;
        o[QStringLiteral("drives")] = drives;
        panel.applyDocument(QJsonDocument(o).toJson());
        QStringList texts;
        for (QLabel *l : panel.findChildren<QLabel *>())
            texts << l->text();
        const QString all = texts.join(QLatin1Char('\n'));
        QVERIFY2(all.contains(QStringLiteral("(1 day)")), qPrintable(all));
        // With its bracket: the fixture's record age grows by the day, and
        // "81 days ago" holds "1 days" too.
        QVERIFY2(!all.contains(QStringLiteral("(1 days")), qPrintable(all));
    }

    void aFinishBeforeTheReplyIsShownWhenTheReplyNamesTheJob()
    {
        DBusClient client;
        RecoveryPanel panel(&client);
        const RecoveryParts p = recoveryPartsOf(panel);
        requestSession(panel, p);
        panel.onJobFinished(QStringLiteral("job-1"), false,
                            QStringLiteral("failed (exit 1): stderr: [a] REFUSED: no boot record -- sudo btrdasd recovery-os record a"));
        QCOMPARE(panel.earlyFinishedCount(), 1);
        panel.onJobStarted(QStringLiteral("job-1"), QStringLiteral("Recovery OS session"));
        QVERIFY2(panel.statusLine().startsWith(QStringLiteral("Not started")), qPrintable(panel.statusLine()));
        QCOMPARE(panel.earlyFinishedCount(), 0);
        QVERIFY(p.upgrade->isEnabled());
    }

    void anEarlyRecordDeferralIsShownAsNotStarted()
    {
        DBusClient client;
        RecoveryPanel panel(&client);
        const RecoveryParts p = recoveryPartsOf(panel);
        panel.applyDocument(recordStaleOnA());
        p.selector->setCurrentIndex(0);
        p.record->click();
        panel.onJobFinished(QStringLiteral("job-5"), false, QStringLiteral("Deferred: a backup is running; nothing was mounted"));
        panel.onJobStarted(QStringLiteral("job-5"), QStringLiteral("Recovery OS record"));
        QVERIFY2(panel.statusLine().startsWith(QStringLiteral("Not started")), qPrintable(panel.statusLine()));
        QVERIFY(panel.statusLine().contains(QStringLiteral("a backup is running")));
        QCOMPARE(panel.earlyFinishedCount(), 0);
    }

    void unrelatedFinishesDoNotAccumulateWhileARequestIsPending()
    {
        DBusClient client;
        RecoveryPanel panel(&client);
        const RecoveryParts p = recoveryPartsOf(panel);
        requestSession(panel, p);
        panel.onJobFinished(QStringLiteral("job-90"), true, QStringLiteral("backup done"));
        panel.onJobFinished(QStringLiteral("job-91"), true, QStringLiteral("backup done"));
        panel.onJobStarted(QStringLiteral("job-1"), QStringLiteral("Recovery OS session"));
        QCOMPARE(panel.facts().ownJobId, QStringLiteral("job-1"));
        QCOMPARE(panel.earlyFinishedCount(), 0);
        // A refused call ends the request and drops what was held for it.
        panel.onJobFinished(QStringLiteral("job-1"), true, QStringLiteral("clean"));
        requestSession(panel, p);
        panel.onJobFinished(QStringLiteral("job-92"), true, QStringLiteral("x"));
        QCOMPARE(panel.earlyFinishedCount(), 1);
        Q_EMIT client.errorOccurred(QStringLiteral("Recovery OS session"), QStringLiteral("refused"));
        QCOMPARE(panel.earlyFinishedCount(), 0);
    }

    void aRecordDeferralIsNotStartedInTheProgressPanel()
    {
        DBusClient client;
        ProgressPanel panel(&client);
        panel.onJobStarted(QStringLiteral("job-1"), QStringLiteral("Recovery OS record"));
        panel.onJobFinished(QStringLiteral("job-1"), false, QStringLiteral("Deferred: a backup is running; nothing was mounted"));
        QLabel *op = panel.findChild<QLabel *>(QStringLiteral("operationLabel"));
        auto *bar = panel.findChild<QProgressBar *>();
        QVERIFY(op && bar);
        QCOMPARE(op->text(), QStringLiteral("Not started"));
        QVERIFY(!bar->styleSheet().contains(QStringLiteral("#cc0000")));
    }

    void onlyARefusalThatOffersTheRecordCommandIsARecordRefusal()
    {
        // A REFUSED line that offers the command, in the script's wording
        QVERIFY(sessionRefusedForRecord(QStringLiteral(
            "failed (exit 1): stderr: [a] REFUSED: the boot record for 'a' has no entry -- or record it now, without a backup: sudo btrdasd recovery-os record a")));
        // Script refusals that do not offer it stay failures (no inspected OS, schema)
        QVERIFY(!sessionRefusedForRecord(QStringLiteral(
            "failed (exit 1): stderr: [a] REFUSED: the boot record for 'a' (checked x, 1 day ago) has no inspected OS (boom)")));
        // A holder's name is not an offer
        QVERIFY(!sessionRefusedForRecord(QStringLiteral("a session is held by btrdasd recovery-os record pid 42")));
    }

    void theRefusedReasonLeadsTheRecordRefusalWords()
    {
        const QString dump = QStringLiteral("boot record for a (/x, schema 3): enabled units  u1, u2, u3 (3); btrbk at boot  may");
        const QString summary = QStringLiteral("failed (exit 1): stderr: ") + dump
            + QStringLiteral("; [a] REFUSED: the record was made before the last session ended; sudo btrdasd recovery-os record a");
        const QString words = recordRefusalWords(summary);
        const qsizetype reason = words.indexOf(QStringLiteral("the record was made before the last session ended"));
        const qsizetype dumpAt = words.indexOf(QStringLiteral("enabled units"));
        QVERIFY2(reason >= 0 && dumpAt >= 0, qPrintable(words));
        QVERIFY2(reason < dumpAt, qPrintable(words));
        QVERIFY(words.startsWith(QStringLiteral("Not started")));
        QVERIFY(words.contains(QStringLiteral("Record button")));
    }

    void anUpgradeRefusedForAStaleRecordSaysSoAndPointsAtRecord()
    {
        DBusClient client;
        RecoveryPanel panel(&client);
        const RecoveryParts p = recoveryPartsOf(panel);
        QVERIFY(p.ok());
        requestSession(panel, p);
        panel.onJobStarted(QStringLiteral("job-1"), QStringLiteral("Recovery OS session"));
        panel.onJobFinished(QStringLiteral("job-1"), false,
                            QStringLiteral("[a] REFUSED: the record was made before this drive's last VM session ended: the OS may have changed in it "
                                           "-- record it now, without a backup: sudo btrdasd recovery-os record system-recovery-A-2tb"));
        const QString line = panel.statusLine();
        QVERIFY2(line.startsWith(QStringLiteral("Not started")), qPrintable(line));
        QVERIFY2(line.contains(QStringLiteral("Record button")), qPrintable(line));
        QVERIFY2(!line.startsWith(QStringLiteral("Failed")), qPrintable(line));
    }

    void aKeptSessionIsNeitherFailedNorDoneInTheRecoveryPanel()
    {
        DBusClient client;
        RecoveryPanel panel(&client);
        const RecoveryParts p = recoveryPartsOf(panel);
        QVERIFY(p.ok());
        requestSession(panel, p);
        panel.onJobStarted(QStringLiteral("job-1"), QStringLiteral("Recovery OS session"));
        panel.onJobFinished(QStringLiteral("job-1"), false, QStringLiteral("kept (exit 3): B is still running"));
        const QString line = panel.statusLine();
        QVERIFY2(!line.startsWith(QStringLiteral("Failed")), qPrintable(line));
        QVERIFY2(line.contains(QStringLiteral("still running in its VM")), qPrintable(line));
        QVERIFY2(line.contains(QStringLiteral("End session")), qPrintable(line));
    }

    void thePanelKnowsItsOwnJobAndItsAttendedness()
    {
        DBusClient client;
        RecoveryPanel panel(&client);
        const RecoveryParts p = recoveryPartsOf(panel);
        QVERIFY(p.ok());
        requestSession(panel, p);
        QVERIFY(!p.upgrade->isEnabled()); // requested, attended
        panel.onJobStarted(QStringLiteral("job-5"), QStringLiteral("Recovery OS session"));
        QCOMPARE(panel.facts().ownJobId, QStringLiteral("job-5"));
        QVERIFY(panel.facts().ownJobAttended);
        panel.onJobFinished(QStringLiteral("job-5"), true, QStringLiteral("clean"));
        QVERIFY(panel.facts().ownJobId.isEmpty());

        // A JobFinished that beats the method reply (a helper refusal) is
        // honoured when jobStarted names the job
        requestSession(panel, p);
        panel.onJobFinished(QStringLiteral("job-8"), false, QStringLiteral("refused: a session job is running"));
        panel.onJobStarted(QStringLiteral("job-8"), QStringLiteral("Recovery OS session"));
        QVERIFY(panel.facts().ownJobId.isEmpty());
        QVERIFY(p.upgrade->isEnabled());
    }

    // --- Final review fixes (8249 stage 3) ----------------------------------

private:
private Q_SLOTS:
    void upgradeIsBlockedWhileAnyDrivesSessionRuns()
    {
        Scenario s = idleA();
        s.b() = s.a();
        s.b().label = QStringLiteral("system-recovery-B-2tb");
        s.b().displayName = QStringLiteral("Drive system-recovery-B-2tb");
        QVERIFY(deriveActions(s.b(), s.doc, s.facts).upgrade.enabled);

        s.a().session = SessionView{QStringLiteral("job:job-7"), std::nullopt, QStringLiteral("running"), std::nullopt};
        DriveActions b = deriveActions(s.b(), s.doc, s.facts);
        QVERIFY(!b.upgrade.enabled);
        QVERIFY2(b.upgrade.why.contains(QStringLiteral("system-recovery-A-2tb")), qPrintable(b.upgrade.why));

        s.a().session.reset();
        s.a().sessionError = QStringLiteral("x.service cannot be read: boom");
        b = deriveActions(s.b(), s.doc, s.facts);
        QVERIFY(!b.upgrade.enabled);
        QCOMPARE(b.upgrade.why, *s.a().sessionError);

        // Scheduling B is not blocked by A's session
        s.facts.unattended = true;
        s.facts.chosenNow = false;
        s.facts.chosenEpoch = s.facts.nowEpoch + 600;
        QVERIFY(deriveActions(s.b(), s.doc, s.facts).schedule.enabled);
    }

    void thePanelRefreshesOnAnyJobSignal()
    {
        DBusClient client; // unavailable: recoveryOsStatusAsync answers at once with an empty document
        RecoveryPanel panel(&client);
        QSignalSpy spy(&client, &DBusClient::recoveryOsStatusResult);
        Q_EMIT client.jobStarted(QStringLiteral("x"), QStringLiteral("BackupRun"));
        QCOMPARE(spy.count(), 1);
        Q_EMIT client.jobFinished(QStringLiteral("x"), true, QString());
        QCOMPARE(spy.count(), 2);
    }

    void theBannerShowsForAnAttendedPairWhenEitherDriveIsWill()
    {
        DBusClient client;
        RecoveryPanel panel(&client);
        const RecoveryParts p = recoveryPartsOf(panel);
        QVERIFY(p.ok());
        panel.applyDocument(twoIdleDrives([](QJsonObject &, QJsonObject &b) {
            b[QStringLiteral("verdict")] = QStringLiteral("will");
        }));
        QStringList prompts;
        panel.setConfirmer([&prompts](const QString &, const QString &text) {
            prompts << text;
            return false; // declined
        });
        p.attended->setChecked(true);
        p.selector->setCurrentIndex(2); // both
        QVERIFY2(p.upgrade->isEnabled(), qPrintable(p.upgrade->toolTip()));
        p.upgrade->click();
        QCOMPARE(prompts.size(), 1);
        QVERIFY(prompts[0].contains(QStringLiteral("this OS runs btrbk at boot")));
        QVERIFY(prompts[0].contains(QStringLiteral("system-recovery-B-2tb")));
        QVERIFY(p.upgrade->isEnabled()); // declined: nothing was requested

        p.selector->setCurrentIndex(1); // B alone, will
        p.upgrade->click();
        QCOMPARE(prompts.size(), 2);
        QVERIFY(p.upgrade->isEnabled());

        p.selector->setCurrentIndex(0); // A alone, may: no banner, requested
        p.upgrade->click();
        QCOMPARE(prompts.size(), 2);
        QVERIFY(!p.upgrade->isEnabled());
    }

    void aFailedRefreshDisablesEverythingWithoutLosingTheCards()
    {
        DBusClient client;
        RecoveryPanel panel(&client);
        panel.applyDocument(fixture());
        const RecoveryParts p = recoveryPartsOf(panel);
        QVERIFY(p.ok());
        p.selector->setCurrentIndex(0);
        QVERIFY(p.clear->isEnabled());

        Q_EMIT client.recoveryOsStatusError(QStringLiteral("polkit denied the status read"));
        for (QPushButton *b : {p.upgrade, p.schedule, p.clear, p.console, p.end, p.record}) {
            QVERIFY(!b->isEnabled());
            QVERIFY2(b->toolTip().contains(QStringLiteral("polkit denied")), qPrintable(b->toolTip()));
        }
        QCOMPARE(p.selector->count(), 3); // the cards and the selection are kept
        QVERIFY(panel.statusLine().contains(QStringLiteral("polkit denied")));

        // The next good document recovers it
        panel.applyDocument(fixture());
        QVERIFY(p.clear->isEnabled());
        QVERIFY(!panel.statusLine().contains(QStringLiteral("polkit denied")));
    }

    // Clear schedule and Schedule share RecoveryOsScheduleSet (time 0 clears) and
    // its one result; the status line says which it was (bd eg4j.9).
    void aClearedScheduleIsSaidClearedNotWritten()
    {
        DBusClient client;
        RecoveryPanel panel(&client);
        panel.applyDocument(fixture());
        const RecoveryParts p = recoveryPartsOf(panel);
        QVERIFY(p.ok());
        const QString unit = QStringLiteral("das-recovery-os-update-system-recovery-A-2tb.timer");

        Q_EMIT client.recoveryOsScheduleResult(unit); // a schedule written
        QVERIFY2(panel.statusLine().startsWith(QStringLiteral("Schedule written")), qPrintable(panel.statusLine()));

        p.selector->setCurrentIndex(0);
        QVERIFY(p.clear->isEnabled()); // the fixture's drive A has a missed schedule
        p.clear->click();
        Q_EMIT client.recoveryOsScheduleResult(unit); // the helper's answer to the clear
        QVERIFY2(panel.statusLine().startsWith(QStringLiteral("Schedule cleared")), qPrintable(panel.statusLine()));
        QVERIFY(panel.statusLine().contains(unit));
    }

    // --- A failed background health refresh is not a modal (bd amsg) --------
    //
    // The status bar and the dashboard ask for health on their own; on
    // 2026-10-21 a slow reply during a backup put three "HealthQuery: Did not
    // receive a reply" dialogs in front of the operator.

    void aFailedHealthReplyIsAHealthErrorNotAnErrorOccurred()
    {
        DBusClient client;
        QSignalSpy modal(&client, &DBusClient::errorOccurred);
        QSignalSpy failed(&client, &DBusClient::refreshFailed);
        QSignalSpy result(&client, &DBusClient::healthQueryResult);
        client.watchHealthQuery(QDBusPendingCall::fromCompletedCall(
            QDBusMessage::createError(QStringLiteral("org.freedesktop.DBus.Error.NoReply"),
                                      QStringLiteral("Did not receive a reply"))));
        QVERIFY(result.wait(2000));
        QCOMPARE(modal.count(), 0);
        QCOMPARE(failed.count(), 1);
        QCOMPARE(failed.at(0).at(0).toString(), QStringLiteral("HealthQuery"));
        QCOMPARE(result.count(), 1);
        QVERIFY(result.at(0).at(0).toString().isEmpty());
    }

    // bd DAS-Backup-Manager-su1b.18: Pause/Resume scrub buttons, enabled only
    // when meaningful, and a paused target reads "Paused", not a bare WARN.
    // A target that is not mounted shows its newest recorded figures, never
    // the 0 that stands for "not measured" (bd DAS-Backup-Manager-su1b.29).
    void anUnmountedDriveShowsItsLastKnownCapacity()
    {
        DBusClient client;
        HealthDashboard health(&client);
        const auto target = [](const QString &label, bool mounted, qint64 total, qint64 used) {
            return QStringLiteral(R"({"serial":"SER1","label":"%1","mounted":%2,"total_bytes":%3,)"
                                  R"("used_bytes":%4,"smart_status":"PASSED","scrub":{}})")
                .arg(label, mounted ? QStringLiteral("true") : QStringLiteral("false"))
                .arg(total)
                .arg(used);
        };
        Q_EMIT client.healthQueryResult(
            QStringLiteral(R"({"targets":[%1,%2,%3,%4,%5],"growth":[)"
                           // Out of date order: the newest date wins, not the last line.
                           R"({"label":"away","entries":[)"
                           R"({"date":"2026-01-02","used_bytes":600,"total_bytes":1000},)"
                           R"({"date":"2026-01-01","used_bytes":500,"total_bytes":1000}]},)"
                           R"({"label":"here","entries":[{"date":"2026-01-02","used_bytes":1,"total_bytes":2}]},)"
                           R"({"label":"unread","entries":[{"date":"2026-01-02","used_bytes":300,"total_bytes":900}]},)"
                           R"({"label":"nocap","entries":[{"date":"2026-01-02","used_bytes":700,"total_bytes":null}]}]})")
                .arg(target(QStringLiteral("away"), false, 0, 0), target(QStringLiteral("here"), true, 100, 40),
                     target(QStringLiteral("unread"), true, 0, 0), target(QStringLiteral("nocap"), false, 0, 0),
                     target(QStringLiteral("never"), false, 0, 0)));

        auto *view = health.findChild<QTableView *>(QStringLiteral("healthDrivesView"));
        QVERIFY(view && view->model());
        const auto cell = [view](const QString &label, int col) {
            for (int r = 0; r < view->model()->rowCount(); ++r)
                if (view->model()->index(r, 1).data().toString() == label)
                    return view->model()->index(r, col);
            return QModelIndex();
        };
        const auto sizes = [&cell](const QString &label) {
            return QStringList{cell(label, 3).data().toString(), cell(label, 4).data().toString(),
                               cell(label, 5).data().toString()};
        };
        const auto size = [](qint64 b) { return FileModel::formatSize(b); };
        const QString dash = QStringLiteral("—");
        const QString day = QLocale().toString(QDate(2026, 1, 2), QLocale::ShortFormat);

        QCOMPARE(sizes(QStringLiteral("away")), (QStringList{size(1000), size(600), size(400)}));
        // Mounted and measured: the live figures, nothing said about their age.
        QCOMPARE(sizes(QStringLiteral("here")), (QStringList{size(100), size(40), size(60)}));
        // Mounted but not readable: the 0 is no reading there either.
        QCOMPARE(sizes(QStringLiteral("unread")), (QStringList{size(900), size(300), size(600)}));
        QCOMPARE(sizes(QStringLiteral("nocap")), (QStringList{dash, size(700), dash}));
        QCOMPARE(sizes(QStringLiteral("never")), (QStringList{dash, dash, dash}));
        for (int col = 3; col <= 5; ++col) {
            const QString tip = cell(QStringLiteral("away"), col).data(Qt::ToolTipRole).toString();
            QVERIFY2(tip.contains(day) && tip.contains(QStringLiteral("not mounted")), qPrintable(tip));
            QVERIFY(cell(QStringLiteral("here"), col).data(Qt::ToolTipRole).toString().isEmpty());
            QVERIFY(cell(QStringLiteral("unread"), col).data(Qt::ToolTipRole).toString().contains(day));
            QVERIFY(!cell(QStringLiteral("never"), col).data(Qt::ToolTipRole).toString().isEmpty());
        }
    }

    void scrubButtonsFollowTheReadingAndAPausedTargetReadsPaused()
    {
        DBusClient client; // no helper reachable in this suite
        HealthDashboard health(&client);
        auto *pause = health.findChild<QPushButton *>(QStringLiteral("healthScrubPauseButton"));
        auto *resume = health.findChild<QPushButton *>(QStringLiteral("healthScrubResumeButton"));
        QVERIFY(pause && resume);
        QVERIFY(!pause->toolTip().isEmpty());
        QVERIFY(!resume->toolTip().isEmpty());
        QVERIFY(!pause->isEnabled());
        QVERIFY(!resume->isEnabled());

        const auto reading = [](const QString &outcome, const QString &status, const QString &extra) {
            return QStringLiteral(
                       R"({"targets":[{"serial":"SER1","label":"primary","mounted":true,)"
                       R"("total_bytes":100,"used_bytes":40,"smart_status":"PASSED",)"
                       R"("scrub":{"status":"%1","last_outcome":"%2"%3}}]})")
                .arg(status, outcome, extra);
        };
        const auto scrubCell = [&health]() {
            auto *v = health.findChild<QTableView *>(QStringLiteral("healthDrivesView"));
            if (v && v->model() && v->model()->rowCount() > 0)
                return v->model()->index(0, 9);
            return QModelIndex();
        };

        // A pass is running: Pause on, Resume off.
        Q_EMIT client.healthQueryResult(reading(QStringLiteral("running"), QStringLiteral("ok"), {}));
        QVERIFY(pause->isEnabled());
        QVERIFY(!resume->isEnabled());

        // Paused by hand: Resume on, Pause off; "Paused" in amber, who and when in the tooltip.
        Q_EMIT client.healthQueryResult(reading(
            QStringLiteral("paused"), QStringLiteral("warn"),
            QStringLiteral(R"(,"paused_since_epoch":1700000000,"paused_by":"requester-x")")));
        QVERIFY(!pause->isEnabled());
        QVERIFY(resume->isEnabled());
        const QModelIndex cell = scrubCell();
        QVERIFY(cell.isValid());
        QCOMPARE(cell.data().toString(), QStringLiteral("Paused"));
        QCOMPARE(cell.data(Qt::ForegroundRole).value<QBrush>().color(), QColor(0xCC, 0x88, 0x00));
        QVERIFY(cell.data(Qt::ToolTipRole).toString().contains(QStringLiteral("requester-x")));

        // Nothing running, nothing paused: both off; a plain WARN stays WARN.
        Q_EMIT client.healthQueryResult(reading(QStringLiteral("finished"), QStringLiteral("warn"), {}));
        QVERIFY(!pause->isEnabled());
        QVERIFY(!resume->isEnabled());
        QCOMPARE(scrubCell().data().toString(), QStringLiteral("WARN"));
    }

    // bd DAS-Backup-Manager-su1b.28: a pass that holds the scrub lock before
    // any target's first attempt can be paused too, and a failed request says
    // which one failed.
    void aScrubPassWithNoAttemptYetCanBePausedAndAFailureNamesTheRequest()
    {
        DBusClient client;
        HealthDashboard health(&client);
        auto *pause = health.findChild<QPushButton *>(QStringLiteral("healthScrubPauseButton"));
        auto *resume = health.findChild<QPushButton *>(QStringLiteral("healthScrubResumeButton"));
        auto *result = health.findChild<QLabel *>(QStringLiteral("healthScrubResult"));
        QVERIFY(pause && resume && result);
        const QString reading = QStringLiteral(
            R"({"scrub_running":%1,"targets":[{"serial":"SER1","label":"primary","mounted":true,)"
            R"("total_bytes":100,"used_bytes":40,"smart_status":"PASSED","scrub":{}}]})");
        Q_EMIT client.healthQueryResult(reading.arg(QStringLiteral("true")));
        QVERIFY(pause->isEnabled());
        QVERIFY(!resume->isEnabled());
        Q_EMIT client.healthQueryResult(reading.arg(QStringLiteral("false")));
        QVERIFY(!pause->isEnabled());

        Q_EMIT client.scrubActionFinished(QStringLiteral("pause"), false, QStringLiteral("not allowed"));
        QCOMPARE(result->text(), QStringLiteral("Pause Scrub failed: not allowed"));
        Q_EMIT client.scrubActionFinished(QStringLiteral("resume"), false, QStringLiteral("not allowed"));
        QCOMPARE(result->text(), QStringLiteral("Resume Scrub failed: not allowed"));
        Q_EMIT client.scrubActionFinished(QStringLiteral("resume"), true, QStringLiteral("Scrub started."));
        QCOMPARE(result->text(), QStringLiteral("Scrub started."));
    }

    void theDashboardKeepsItsLastReadingAndSaysWhenItWasTaken()
    {
        DBusClient client;
        HealthDashboard health(&client);
        const QString good = QStringLiteral(
            R"({"targets":[{"serial":"SER1","label":"primary","mounted":true,)"
            R"("total_bytes":100,"used_bytes":40,"smart_status":"PASSED"}]})");
        const auto driveRows = [&health] {
            int rows = 0;
            for (auto *v : health.findChildren<QTableView *>())
                rows += v->model() ? v->model()->rowCount() : 0;
            return rows;
        };
        Q_EMIT client.healthQueryResult(good);
        QCOMPARE(driveRows(), 1);
        QVERIFY(health.statusNote().isEmpty());

        Q_EMIT client.refreshFailed(QStringLiteral("ScheduleGet"), QStringLiteral("other call"));
        QVERIFY(health.statusNote().isEmpty()); // only HealthQuery is the dashboard's
        Q_EMIT client.refreshFailed(QStringLiteral("HealthQuery"), QStringLiteral("Did not receive a reply"));
        Q_EMIT client.healthQueryResult({});
        QCOMPARE(driveRows(), 1); // the last good reading stays
        const QString note = health.statusNote();
        QVERIFY2(note.contains(QStringLiteral("Did not receive a reply")), qPrintable(note));
        QVERIFY2(note.contains(QTime::currentTime().toString(QStringLiteral("HH:"))), qPrintable(note));

        Q_EMIT client.healthQueryResult(good); // the next good reading clears it
        QVERIFY(health.statusNote().isEmpty());
    }

    void aDashboardThatNeverReadHealthSaysSoWithoutATime()
    {
        DBusClient client;
        HealthDashboard health(&client);
        Q_EMIT client.refreshFailed(QStringLiteral("HealthQuery"), QStringLiteral("denied"));
        const QString note = health.statusNote();
        QVERIFY2(note.contains(QStringLiteral("denied")), qPrintable(note));
        QVERIFY2(note.contains(QStringLiteral("no reading yet")), qPrintable(note));
    }

    // --- The Growth tab (bd DAS-Backup-Manager-3gzs.15) ---------------------

    // A health reading whose growth holds a retired series that ended 200 days
    // ago (sorted first, as the helper's BTreeMap sorts "/mnt/..." before
    // letters) and the current target "primary": a reading a day for the
    // last 30 days, growing 10 GiB a day, capacity 1000 GiB, the 3 oldest
    // with no capacity known (null).
    static QString growthReading()
    {
        constexpr qint64 gib = qint64{1} << 30;
        const QDate today = QDate::currentDate();
        QJsonArray old;
        for (int i = 0; i < 10; ++i) {
            old.append(QJsonObject{
                {QStringLiteral("date"), today.addDays(-209 + i).toString(Qt::ISODate)},
                {QStringLiteral("used_bytes"), 100 * gib},
                {QStringLiteral("total_bytes"), QJsonValue()},
            });
        }
        QJsonArray primary;
        for (int i = 0; i < 30; ++i) {
            primary.append(QJsonObject{
                {QStringLiteral("date"), today.addDays(-29 + i).toString(Qt::ISODate)},
                {QStringLiteral("used_bytes"), (200 + 10 * i) * gib},
                {QStringLiteral("total_bytes"), i < 3 ? QJsonValue() : QJsonValue(1000 * gib)},
            });
        }
        const QJsonObject root{
            {QStringLiteral("targets"),
             QJsonArray{QJsonObject{{QStringLiteral("label"), QStringLiteral("primary")},
                                    {QStringLiteral("serial"), QStringLiteral("SER1")},
                                    {QStringLiteral("mounted"), false},
                                    {QStringLiteral("total_bytes"), 0},
                                    {QStringLiteral("used_bytes"), 0}}}},
            {QStringLiteral("growth"),
             QJsonArray{QJsonObject{{QStringLiteral("label"), QStringLiteral("/mnt/backup-system")},
                                    {QStringLiteral("entries"), old}},
                        QJsonObject{{QStringLiteral("label"), QStringLiteral("primary")},
                                    {QStringLiteral("entries"), primary}}}},
        };
        return QString::fromUtf8(QJsonDocument(root).toJson(QJsonDocument::Compact));
    }

    static QTableView *growthTable(HealthDashboard &health)
    {
        for (auto *v : health.findChildren<QTableView *>()) {
            if (v->objectName() != QLatin1String("healthDrivesView"))
                return v;
        }
        return nullptr;
    }

    // The row of `label` on `date`, or -1.
    static int growthRow(QTableView *v, const QString &label, const QDate &date)
    {
        for (int r = 0; r < v->model()->rowCount(); ++r) {
            if (v->model()->index(r, 1).data().toString() == label
                && v->model()->index(r, 0).data().toString() == date.toString(Qt::ISODate))
                return r;
        }
        return -1;
    }

    static QDateTimeAxis *growthAxisX(HealthDashboard &health)
    {
        auto *view = health.findChild<QChartView *>();
        if (!view)
            return nullptr;
        for (auto *a : view->chart()->axes(Qt::Horizontal)) {
            if (auto *d = qobject_cast<QDateTimeAxis *>(a))
                return d;
        }
        return nullptr;
    }

    // The chart stopped at the first series' last day: only the Y axis was
    // ranged, so the date axis kept the span of the first series attached.
    void theGrowthChartsDateAxisReachesTodayWhateverSeriesComesFirst()
    {
        DBusClient client;
        HealthDashboard health(&client);
        Q_EMIT client.healthQueryResult(growthReading());
        QDateTimeAxis *axis = growthAxisX(health);
        QVERIFY(axis);
        const QDate today = QDate::currentDate();
        QVERIFY2(axis->max().date() >= today, qPrintable(axis->max().toString(Qt::ISODate)));
        // Opens on 90 days ending today.
        QVERIFY2(axis->min().date() <= today.addDays(-89) && axis->min().date() >= today.addDays(-91),
                 qPrintable(axis->min().toString(Qt::ISODate)));
    }

    // Every row has its own projection from the 14 days up to it, not only
    // the newest row.
    void everyGrowthRowProjectsItsOwnFullDate()
    {
        DBusClient client;
        HealthDashboard health(&client);
        Q_EMIT client.healthQueryResult(growthReading());
        auto *v = growthTable(health);
        QVERIFY(v);
        const QDate today = QDate::currentDate();
        // 10 days ago: used 390 GiB of 1000, growing 10 GiB a day: 61 days on.
        const int r = growthRow(v, QStringLiteral("primary"), today.addDays(-10));
        QVERIFY(r >= 0);
        QCOMPARE(v->model()->index(r, 4).data().toString(),
                 today.addDays(-10 + 61).toString(Qt::ISODate));
        QCOMPARE(v->model()->index(r, 3).data().toString(), FileModel::formatSize(qint64{610} << 30));
        // The first day has no history before it: said in words.
        const int first = growthRow(v, QStringLiteral("primary"), today.addDays(-29));
        QVERIFY(first >= 0);
        QCOMPARE(v->model()->index(first, 4).data().toString(), QStringLiteral("not enough history"));
    }

    // A capacity the helper could not give (null) is "unknown", saying why,
    // never a bare dash or a 0.
    void aGrowthRowWithNoCapacitySaysUnknownAndWhy()
    {
        DBusClient client;
        HealthDashboard health(&client);
        Q_EMIT client.healthQueryResult(growthReading());
        auto *v = growthTable(health);
        QVERIFY(v);
        const int r = growthRow(v, QStringLiteral("primary"), QDate::currentDate().addDays(-28));
        QVERIFY(r >= 0);
        const QModelIndex freeCell = v->model()->index(r, 3);
        QCOMPARE(freeCell.data().toString(), QStringLiteral("unknown"));
        QVERIFY(!freeCell.data(Qt::ToolTipRole).toString().isEmpty());
        QCOMPARE(v->model()->index(r, 4).data().toString(), QStringLiteral("capacity unknown"));
    }

    // A series that is no current target is retired: hidden until asked
    // for, then grey and dashed, named "(retired)".
    void retiredGrowthSeriesAreHiddenUntilShown()
    {
        DBusClient client;
        HealthDashboard health(&client);
        Q_EMIT client.healthQueryResult(growthReading());
        auto *v = growthTable(health);
        QVERIFY(v);
        const auto rowsOf = [v](const QString &label) {
            int n = 0;
            for (int r = 0; r < v->model()->rowCount(); ++r)
                n += v->model()->index(r, 1).data().toString() == label ? 1 : 0;
            return n;
        };
        QCOMPARE(rowsOf(QStringLiteral("/mnt/backup-system")), 0);
        QCOMPARE(rowsOf(QStringLiteral("primary")), 30);
        auto *show = health.findChild<QCheckBox *>(QStringLiteral("growthShowRetired"));
        QVERIFY(show);
        QVERIFY(!show->isChecked());
        QVERIFY(!show->toolTip().isEmpty());
        show->setChecked(true);
        QCOMPARE(rowsOf(QStringLiteral("/mnt/backup-system")), 10);
        auto *view = health.findChild<QChartView *>();
        bool named = false;
        for (auto *s : view->chart()->series()) {
            if (s->name() == QStringLiteral("/mnt/backup-system (retired)")) {
                named = true;
                auto *line = qobject_cast<QLineSeries *>(s);
                QVERIFY(line);
                QCOMPARE(line->pen().style(), Qt::DashLine);
            }
        }
        QVERIFY(named);
    }

    // The range buttons and Reset, each with a tooltip; "All" reaches back to
    // the oldest reading shown.
    void theGrowthRangeButtonsMoveTheDateAxis()
    {
        DBusClient client;
        HealthDashboard health(&client);
        Q_EMIT client.healthQueryResult(growthReading());
        for (const char *name :
             {"growthRange30", "growthRange90", "growthRange365", "growthRangeAll", "growthRangeReset"}) {
            auto *b = health.findChild<QPushButton *>(QLatin1String(name));
            QVERIFY2(b, name);
            QVERIFY2(!b->toolTip().isEmpty(), name);
        }
        const QDate today = QDate::currentDate();
        health.findChild<QPushButton *>(QStringLiteral("growthRange30"))->click();
        QVERIFY(growthAxisX(health)->min().date() >= today.addDays(-31));
        health.findChild<QPushButton *>(QStringLiteral("growthRangeAll"))->click();
        QCOMPARE(growthAxisX(health)->min().date(), today.addDays(-29)); // retired hidden
        health.findChild<QCheckBox *>(QStringLiteral("growthShowRetired"))->setChecked(true);
        health.findChild<QPushButton *>(QStringLiteral("growthRangeAll"))->click();
        QCOMPARE(growthAxisX(health)->min().date(), today.addDays(-209));
        QCOMPARE(growthAxisX(health)->max().date(), today);
    }

    void theStatusLineSaysUnknownNeverZeroOrStale()
    {
        const QString stats = QStringLiteral(R"({"db_size_bytes":2048,"snapshots":7})");
        const QString sched = QStringLiteral(R"({"next_incremental":"03:10"})");
        const QString health = QStringLiteral(R"({"targets":[{"mounted":true},{"mounted":false}]})");

        StatusText all = StatusText::assemble(stats, sched, health, {});
        QCOMPARE(all.text, QStringLiteral("Next: 03:10 | 1 targets online | DB: 2.0 KiB | 7 snapshots"));
        QVERIFY(all.toolTip.isEmpty());

        // Nothing came back and every call failed: unknown, not "DB: 0 B | 0 snapshots"
        const QStringList failed{QStringLiteral("IndexStats: x"), QStringLiteral("HealthQuery: y")};
        StatusText none = StatusText::assemble({}, {}, {}, failed);
        QCOMPARE(none.text, QStringLiteral("health unavailable | DB: unknown"));
        QVERIFY2(none.toolTip.contains(QStringLiteral("IndexStats: x")) &&
                 none.toolTip.contains(QStringLiteral("HealthQuery: y")), qPrintable(none.toolTip));

        // No health reply and no failure (helper not reachable): left out, not claimed
        QCOMPARE(StatusText::assemble(stats, {}, {}, {}).text,
                 QStringLiteral("DB: 2.0 KiB | 7 snapshots"));
    }

    // The dashboard's Last Backup line is the age of the newest successful
    // run in the history, whatever the targets are doing
    // (bd DAS-Backup-Manager-5237.18)
    void lastBackupLineIsTheAgeOfTheLastSuccessfulRun()
    {
        QCOMPARE(StatusText::lastBackupLine(7200), QStringLiteral("2 hours ago"));
        QCOMPARE(StatusText::lastBackupLine(300), QStringLiteral("5 minutes ago"));
        QCOMPARE(StatusText::lastBackupLine(-1), QStringLiteral("Unknown"));
    }

    // --- Live-panel findings (Task 8, 2026-10-09) ----------------------------

    void tooltipsWrapAndCardTitlesDoNotRepeatTheSerial()
    {
        DBusClient client;
        RecoveryPanel panel(&client);
        panel.applyDocument(twoIdleDrives([](QJsonObject &a, QJsonObject &b) {
            // A display name that already carries the serial, as the author's config does
            a[QStringLiteral("display_name")] = QStringLiteral("2TB Recovery A (Bay 1, SER-system-recovery-A-2tb)");
            b[QStringLiteral("display_name")] = QStringLiteral("Drive B");
        }));
        const RecoveryParts p = recoveryPartsOf(panel);
        QVERIFY(p.ok());
        // Qt wraps only rich-text tooltips: every tooltip is one
        for (QPushButton *b : {p.upgrade, p.schedule, p.clear, p.console, p.end, p.record})
            QVERIFY2(b->toolTip().startsWith(QStringLiteral("<qt>")), qPrintable(b->toolTip()));
        QVERIFY(p.attended->toolTip().startsWith(QStringLiteral("<qt>")));
        QVERIFY(p.selector->toolTip().startsWith(QStringLiteral("<qt>")));
        // The serial is appended only when the display name lacks it
        const auto boxes = panel.findChildren<QGroupBox *>();
        QStringList titles;
        for (QGroupBox *g : boxes)
            titles << g->title();
        QVERIFY2(titles.contains(QStringLiteral("2TB Recovery A (Bay 1, SER-system-recovery-A-2tb)")), qPrintable(titles.join(QStringLiteral(" | "))));
        QVERIFY2(titles.contains(QStringLiteral("Drive B (SER-system-recovery-A-2tb)")), qPrintable(titles.join(QStringLiteral(" | "))));
    }
};

// No test may reach a real btrdasd-helper: on a host where one runs, a panel
// test calling backupRun started a real backup (2026-10-20, bd turs). ctest
// already points the system bus at nothing (gui/CMakeLists.txt); the binary
// does it too, before the first connection, so running it by hand is as safe.
int main(int argc, char **argv)
{
    qputenv("DBUS_SYSTEM_BUS_ADDRESS", QByteArrayLiteral("unix:path=/nonexistent/btrdasd-gui-smoketest"));
    QApplication app(argc, argv);
    app.setAttribute(Qt::AA_Use96Dpi, true);
    QTEST_SET_MAIN_SOURCE_PATH
    GuiSmokeTest tc;
    return QTest::qExec(&tc, argc, argv);
}
#include "smoketest.moc"
