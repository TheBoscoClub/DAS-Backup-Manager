cmake_minimum_required(VERSION 3.25)

set(QT_MIN_VERSION "6.6.0")
set(KF_MIN_VERSION "6.0.0")

find_package(ECM ${KF_MIN_VERSION} REQUIRED NO_MODULE)
set(CMAKE_MODULE_PATH ${ECM_MODULE_PATH})

include(KDEInstallDirs)
include(KDECMakeSettings)
include(KDECompilerSettings NO_POLICY_SCOPE)
include(FeatureSummary)

find_package(Qt6 ${QT_MIN_VERSION} CONFIG REQUIRED COMPONENTS
    Core
    Widgets
    DBus
    Charts
)

find_package(KF6 ${KF_MIN_VERSION} REQUIRED COMPONENTS
    CoreAddons
    I18n
    XmlGui
    ConfigWidgets
    IconThemes
    Crash
    KIO
    Notifications
    StatusNotifierItem
    ColorScheme
)

add_executable(btrdasd-gui)

target_sources(btrdasd-gui PRIVATE
    src/main.cpp
    src/mainwindow.cpp
    src/snapshotmodel.cpp
    src/filemodel.cpp
    src/searchmodel.cpp
    src/snapshottimeline.cpp
    src/indexrunner.cpp
    src/snapshotwatcher.cpp
    src/restoreaction.cpp
    src/settingsdialog.cpp
    src/dbusclient.cpp
    src/sidebar.cpp
    src/progresspanel.cpp
    src/backuphistory.cpp
    src/backuppanel.cpp
    src/panelconfig.cpp
    src/backupsteps.cpp
    src/statustext.cpp
    src/healthdashboard.cpp
    src/growthmath.cpp
    src/recoverystatus.cpp
    src/recoverypanel.cpp
    src/configdialog.cpp
    src/coveragedialog.cpp
    src/raidacceptdialog.cpp
    src/snapshotbrowser.cpp
)

target_compile_features(btrdasd-gui PRIVATE cxx_std_20)
# GCC 14 (Debian trixie) reports a false maybe-uninitialized inside Qt's list
# code for a moved std::optional<QString>; it stays a warning, not an error
# (bd DAS-Backup-Manager-2kb1.29).
target_compile_options(btrdasd-gui PRIVATE -Wall -Wextra -Wpedantic -Werror
    $<$<CXX_COMPILER_ID:GNU>:-Wno-error=maybe-uninitialized>)
target_compile_definitions(btrdasd-gui PRIVATE
    BTRDASD_VERSION="${CMAKE_PROJECT_VERSION}")

target_link_libraries(btrdasd-gui PRIVATE
    Qt6::Core
    Qt6::Widgets
    Qt6::DBus
    Qt6::Charts
    KF6::CoreAddons
    KF6::I18n
    KF6::XmlGui
    KF6::ConfigWidgets
    KF6::IconThemes
    KF6::Crash
    KF6::KIOWidgets
    KF6::Notifications
    KF6::StatusNotifierItem
    KF6::ColorScheme
)

install(TARGETS btrdasd-gui ${KDE_INSTALL_TARGETS_DEFAULT_ARGS})
install(FILES btrdasd-gui.notifyrc DESTINATION ${KDE_INSTALL_KNOTIFYRCDIR})
install(FILES src/btrdasd-gui.rc DESTINATION ${KDE_INSTALL_KXMLGUIDIR}/btrdasd-gui)
install(FILES org.theboscoclub.btrdasd-gui.desktop DESTINATION ${KDE_INSTALL_APPDIR})
install(FILES icons/btrdasd-gui.svg DESTINATION ${KDE_INSTALL_ICONDIR}/hicolor/scalable/apps)

feature_summary(WHAT ALL INCLUDE_QUIET_PACKAGES FATAL_ON_MISSING_REQUIRED_PACKAGES)

# Tests — headless smoke suite (bd DAS-Backup-Manager-a59).
#
# Deliberately smoke, not interaction: the GUI is a thin D-Bus view over
# btrdasd, whose logic the Rust suite covers, and the click-simulation suite
# deleted in March 2026 was brittle. This covers the part with no Rust
# equivalent — pure formatting the user reads, D-Bus error mapping, and that
# every panel constructs when the helper is unavailable.
#
# Runs under the offscreen QPA platform, so it needs neither a display nor a
# session bus and is safe in CI.
if(BUILD_TESTING)
    find_package(Qt6 ${QT_MIN_VERSION} CONFIG REQUIRED COMPONENTS Test)
    include(ECMAddTests)

    add_executable(gui-smoketest
        tests/smoketest.cpp
        src/dbusclient.cpp
        src/filemodel.cpp
        src/healthdashboard.cpp
        src/growthmath.cpp
        src/backuphistory.cpp
        src/backupsteps.cpp
        src/statustext.cpp
        src/backuppanel.cpp
        src/configdialog.cpp
        src/coveragedialog.cpp
        src/raidacceptdialog.cpp
        src/panelconfig.cpp
        src/progresspanel.cpp
        src/indexrunner.cpp
        src/recoverystatus.cpp
        src/recoverypanel.cpp
    )
    # The status-document contract: the file a panel.rs test writes.
    target_compile_definitions(gui-smoketest PRIVATE
        RECOVERY_FIXTURE_PATH="${CMAKE_CURRENT_SOURCE_DIR}/tests/fixtures/recovery-status.json"
        PANEL_FIXTURE_PATH="${CMAKE_CURRENT_SOURCE_DIR}/tests/fixtures/panel-config.json")
    target_link_libraries(gui-smoketest PRIVATE
        Qt6::Test
        Qt6::Widgets
        Qt6::DBus
        Qt6::Charts
        KF6::CoreAddons
        KF6::I18n
        KF6::XmlGui
        KF6::ConfigWidgets
        KF6::IconThemes
        KF6::Crash
        KF6::KIOCore
        KF6::KIOWidgets
        KF6::Notifications
        KF6::StatusNotifierItem
        KF6::ColorScheme
    )
    add_test(NAME gui-smoketest COMMAND gui-smoketest)
    # The Growth tab's arithmetic, without a widget (bd DAS-Backup-Manager-3gzs.15):
    # each row's full-by projection and free space, retired series, colours,
    # the date ranges, zoom, pan and the value axis.
    add_executable(gui-growthmath tests/growthmath_test.cpp src/growthmath.cpp)
    target_compile_features(gui-growthmath PRIVATE cxx_std_20)
    target_compile_options(gui-growthmath PRIVATE -Wall -Wextra -Wpedantic -Werror)
    target_link_libraries(gui-growthmath PRIVATE Qt6::Test Qt6::Core Qt6::Gui)
    add_test(NAME gui-growthmath COMMAND gui-growthmath)
    # Every KNotification event id has an [Event/<id>] group in the notifyrc.
    add_test(NAME gui-notifyrc
        COMMAND ${CMAKE_COMMAND} -DGUI_DIR=${CMAKE_CURRENT_SOURCE_DIR}
                -P ${CMAKE_CURRENT_SOURCE_DIR}/tests/check-notifyrc.cmake)
    # The suite assumes no helper is reachable. On a host where btrdasd-helper
    # runs, the panels it builds would ask the installed helper — root, on the
    # real system bus — for history and health from the live index. A system
    # bus address that cannot exist keeps every run on the unavailable path.
    # The binary sets the same dead address itself before its first connection
    # (gui/tests/smoketest.cpp main(), bd DAS-Backup-Manager-turs), so
    # bin/gui-smoketest run by hand stays off the system bus too; the property
    # below is the same guard, set from outside.
    set_tests_properties(gui-smoketest PROPERTIES
        ENVIRONMENT "QT_QPA_PLATFORM=offscreen;DBUS_SYSTEM_BUS_ADDRESS=unix:path=/nonexistent/btrdasd-gui-smoketest"
    )
endif()
