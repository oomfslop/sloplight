#pragma once

#include <QSemaphore>
#include <QSet>
#include <QSize>
#include <QPoint>
#include <QHash>
#include <QWaitCondition>
#include <QMutex>
#include <atomic>
#include <condition_variable>
#include <memory>
#include <mutex>
#include <vector>
#include <QAtomicInt>
#include <QSharedPointer>
#include <QQuickWindow>
#include <QHostAddress>
#include <QThread>

#include <Limelight.h>
#include <opus_multistream.h>
#include "settings/streamingpreferences.h"
#include "input/input.h"
#include "video/decoder.h"
#include "audio/renderers/renderer.h"
#include "video/overlaymanager.h"
#include <QJsonObject>
#include <QJsonArray>
#include <QVector>
#include <QRect>
#include "quickmenu.h"
#include "clipboard.h"

// SDL_USEREVENT codes shared with helper classes
#define SDL_CODE_QUICKMENU_TIMER 106
#define SDL_CODE_CLIPBOARD_SYNCED 107
#define SDL_CODE_QUICKMENU_TOAST 108
#define SDL_CODE_APPWINDOW_CMD 109
#define SDL_CODE_HOST_CURSOR 110

class SupportedVideoFormatList : public QList<int>
{
public:
    operator int() const
    {
        int value = 0;

        for (const int v : *this) {
            value |= v;
        }

        return value;
    }

    void
    removeByMask(int mask)
    {
        int i = 0;
        while (i < this->length()) {
            if (this->value(i) & mask) {
                this->removeAt(i);
            }
            else {
                i++;
            }
        }
    }

    void
    deprioritizeByMask(int mask)
    {
        QList<int> deprioritizedList;

        int i = 0;
        while (i < this->length()) {
            if (this->value(i) & mask) {
                deprioritizedList.append(this->takeAt(i));
            }
            else {
                i++;
            }
        }

        this->append(std::move(deprioritizedList));
    }

    int maskByServerCodecModes(int serverCodecModes)
    {
        int mask = 0;

        const QMap<int, int> mapping = {
            {SCM_H264, VIDEO_FORMAT_H264},
            {SCM_H264_HIGH8_444, VIDEO_FORMAT_H264_HIGH8_444},
            {SCM_HEVC, VIDEO_FORMAT_H265},
            {SCM_HEVC_MAIN10, VIDEO_FORMAT_H265_MAIN10},
            {SCM_HEVC_REXT8_444, VIDEO_FORMAT_H265_REXT8_444},
            {SCM_HEVC_REXT10_444, VIDEO_FORMAT_H265_REXT10_444},
            {SCM_AV1_MAIN8, VIDEO_FORMAT_AV1_MAIN8},
            {SCM_AV1_MAIN10, VIDEO_FORMAT_AV1_MAIN10},
            {SCM_AV1_HIGH8_444, VIDEO_FORMAT_AV1_HIGH8_444},
            {SCM_AV1_HIGH10_444, VIDEO_FORMAT_AV1_HIGH10_444},
            {SCM_PYROWAVE, VIDEO_FORMAT_PYROWAVE},
            {SCM_PYROWAVE_444, VIDEO_FORMAT_PYROWAVE_444},
            {SCM_PYROWAVE_HDR10, VIDEO_FORMAT_PYROWAVE_HDR10},
            {SCM_PYROWAVE_HDR10_444, VIDEO_FORMAT_PYROWAVE_HDR10_444},
        };

        for (QMap<int, int>::const_iterator it = mapping.cbegin(); it != mapping.cend(); ++it) {
            if (serverCodecModes & it.key()) {
                mask |= it.value();
                serverCodecModes &= ~it.key();
            }
        }

        // Make sure nobody forgets to update this for new SCM values
        SDL_assert(serverCodecModes == 0);

        int val = *this;
        return val & mask;
    }
};

class Session : public QObject
{
    Q_OBJECT

    friend class SdlInputHandler;
    friend class DeferredSessionCleanupTask;
    friend class AsyncConnectionStartThread;
    friend class ClipboardSyncTask;
    friend class QuickMenu;

public:
    explicit Session(NvComputer* computer, NvApp& app, StreamingPreferences *preferences = nullptr);
    virtual ~Session();

    Q_INVOKABLE bool initialize(QQuickWindow* qtWindow);
    Q_INVOKABLE void start();
    Q_INVOKABLE void interrupt();

    // Draw the host cursor locally: the host leaves it out of the capture and
    // sends its shape. Always on for app windows.
    void setHideHostCursor(bool hide) { m_HideHostCursor = hide; }
    void setEfficientEncoding(bool efficient, bool quietIdle) { m_EfficientEncoding = efficient; m_QuietIdle = quietIdle; }
    void setTrackpadGestures(bool enabled) { m_TrackpadGestures = enabled; }

    // App-window streaming (desk mode): the stream is the client's desk, a
    // host display that mirrors this screen (SDL global points); every window
    // on it is a Mac window of its own and the SDL window is a hidden key
    // window. Implies windowed mode.
    struct AppWindowInfo {
        QByteArray iconPng;       // process icon until the first desk window has one
        int dpi = 96;             // host DPI of the desk
        double pointsPerPx = 0;   // Mac points per desk pixel (0: from dpi, 96 dpi to the point)
        bool desk = true;         // accepted from the config; app windows are always desk sessions
        bool standby = false;     // an empty desk keeps the stream: standing by for windows
        QRect screenPts;
    };
    void setAppWindow(const AppWindowInfo& info) { m_AppWindow = info; m_IsAppWindow = true; }
    bool isAppWindow() const { return m_IsAppWindow; }
    // Points per host pixel for the desk (logical-size parity with the host)
    double appWindowScale() const;  // points per host pixel (the screen's backing scale)

    void setTestWindow(int x, int y, int w, int h)
    {
        m_TestWindow = QRect(x, y, w, h);
        m_HasTestWindow = true;
    }
    Q_PROPERTY(QStringList launchWarnings MEMBER m_LaunchWarnings NOTIFY launchWarningsChanged);

    static
    void getDecoderInfo(SDL_Window* window,
                        bool& isHardwareAccelerated, bool& isFullScreenOnly,
                        bool& isHdrSupported, QSize& maxResolution);

    static Session* get()
    {
        return s_ActiveSession;
    }

    Overlay::OverlayManager& getOverlayManager()
    {
        return m_OverlayManager;
    }

    void flushWindowEvents();

    QStringList launchWarnings() const
    {
        return m_LaunchWarnings;
    }

    bool didNetworkPathChange() const
    {
        return m_NetworkPathChanged;
    }

    // Display to open the stream on when no Qt window is available
    // (helper mode), given as the display's top-left corner in global
    // screen coordinates.
    void setPreferredDisplayOrigin(int x, int y)
    {
        m_PreferredDisplayOrigin = QPoint(x, y);
        m_HasPreferredDisplayOrigin = true;
    }

    void setShouldExit(bool quitHostApp = false);

    // Ends the stream. If quitHostApp is true, the app on the host is quit
    // too, regardless of the user's preference.
    void requestDisconnect(bool quitHostApp);

    // Shows or hides the in-stream quick menu overlay
    void toggleQuickMenu();

    enum class ClipboardDirection {
        ToHost,
        FromHost,
    };

    // What a ClipboardSyncTask hands back to the main thread
    struct ClipboardSyncResult {
        ClipboardDirection direction;
        // The host clipboard after the sync; formats (from the host) are
        // empty when it hasn't changed since the last sync
        QString hostSequence;
        QVector<Clipboard::Format> formats;
        bool force;
        qint64 localChangeCount;
        bool succeeded;
    };

    // Starts an asynchronous clipboard sync with an Apollo host. Unless
    // forced (from the quick menu, with the result shown in a toast),
    // only a side that changed since the last sync is copied.
    void syncClipboard(ClipboardDirection direction, bool force);

    // The host types in the language of our keyboard input source (Sloplight server)
    void syncKeyboardLanguage(bool force);

signals:
    void stageStarting(QString stage);

    void stageFailed(QString stage, int errorCode, QString failingPorts);

    void connectionStarted();

    void displayLaunchError(QString text);

    void quitStarting();

    void sessionFinished(int portTestResult);

    // Emitted after sessionFinished() when the session is ready to be destroyed
    void readyForDeletion();

    // App-window streaming: window state changes the launcher must forward to
    // the host (resize, focus, minimize, restore, close)
    void appWindowEvent(QJsonObject event);

    void launchWarningsChanged();

private:
    void exec();

    bool startConnectionAsync();

    void startNetworkPathWatcher();

    void stopNetworkPathWatcher();

    void watchNetworkPath();

    bool hasNetworkPathChanged();

    void requestReconnect();

    bool reconnectIfNetworkPathChanged();

    bool validateLaunch(SDL_Window* testWindow);

    void emitLaunchWarning(QString text);

    bool populateDecoderProperties(SDL_Window* window);

    IAudioRenderer* createAudioRenderer(const POPUS_MULTISTREAM_CONFIGURATION opusConfig);

    bool initializeAudioRenderer();

    bool testAudio(int audioConfiguration);

    int getAudioRendererCapabilities(int audioConfiguration);

    void getWindowDimensions(int desiredWidth, int desiredHeight, bool onlyPixelPerfect,
                             int& x, int& y,
                             int& width, int& height);

    void toggleFullscreen();

    void notifyMouseEmulationMode(bool enabled);

    bool isClipboardSyncAllowed(ClipboardDirection direction);

    void onClipboardSynced(const ClipboardSyncResult& result);

    void updateOptimalWindowDisplayMode();

    enum class DecoderAvailability {
        None,
        Software,
        Hardware
    };

    static
    DecoderAvailability getDecoderAvailability(SDL_Window* window,
                                               StreamingPreferences::VideoDecoderSelection vds,
                                               int videoFormat, int width, int height, int frameRate);

    static
    bool chooseDecoder(StreamingPreferences::VideoDecoderSelection vds,
                       StreamingPreferences::RendererSelection renderer,
                       SDL_Window* window, int videoFormat, int width, int height,
                       int frameRate, bool enableVsync, bool enableFramePacing,
                       bool testOnly,
                       IVideoDecoder*& chosenDecoder);

    static
    void clStageStarting(int stage);

    static
    void clStageFailed(int stage, int errorCode);

    static
    void clConnectionTerminated(int errorCode);

    static
    void clLogMessage(const char* format, ...);

    static
    void clRumble(unsigned short controllerNumber, unsigned short lowFreqMotor, unsigned short highFreqMotor);

    static
    void clConnectionStatusUpdate(int connectionStatus);

    static
    void clSetHdrMode(bool enabled);

    static
    void clRumbleTriggers(uint16_t controllerNumber, uint16_t leftTrigger, uint16_t rightTrigger);

    static
    void clSetMotionEventState(uint16_t controllerNumber, uint8_t motionType, uint16_t reportRateHz);

    static
    void clSetControllerLED(uint16_t controllerNumber, uint8_t r, uint8_t g, uint8_t b);

    static
    void clSetAdaptiveTriggers(uint16_t controllerNumber, uint8_t eventFlags, uint8_t typeLeft, uint8_t typeRight, uint8_t *left, uint8_t *right);

    static
    void clHostCursor(const HOST_CURSOR* cursor);

    static
    bool isTrackpadActive(void* context);

    static
    int arInit(int audioConfiguration,
               const POPUS_MULTISTREAM_CONFIGURATION opusConfig,
               void* arContext, int arFlags);

    static
    void arCleanup();

    static
    void arDecodeAndPlaySample(char* sampleData, int sampleLength);

    static
    int drSetup(int videoFormat, int width, int height, int frameRate, void*, int);

    static
    void drCleanup();

    static
    int drSubmitDecodeUnit(PDECODE_UNIT du);

    StreamingPreferences* m_Preferences;
    bool m_IsFullScreen;
    SupportedVideoFormatList m_SupportedVideoFormats; // Sorted in order of descending priority
    STREAM_CONFIGURATION m_StreamConfig;
    DECODER_RENDERER_CALLBACKS m_VideoCallbacks;
    AUDIO_RENDERER_CALLBACKS m_AudioCallbacks;
    NvComputer* m_Computer;
    NvApp m_App;
    SDL_Window* m_Window;
    IVideoDecoder* m_VideoDecoder;
    SDL_mutex* m_DecoderLock;
    bool m_AudioMuted;
    Uint32 m_FullScreenFlag;
    QQuickWindow* m_QtWindow;
    QPoint m_PreferredDisplayOrigin;
    bool m_HasPreferredDisplayOrigin;

    QRect m_TestWindow;
    bool m_HasTestWindow = false;
    bool m_HideHostCursor = false;
    bool m_EfficientEncoding = false;
    bool m_QuietIdle = false;
    bool m_TrackpadGestures = true;
    void* m_TrackpadWatch = nullptr;
    // App-window streaming = desk mode (m_IsAppWindow is the desk-session flag)
    AppWindowInfo m_AppWindow;
    bool m_IsAppWindow = false;
    void handleAppWindowCommand(const QJsonObject& cmd);
    struct DeskWin {
        quint64 hwnd = 0, owner = 0;
        int kind = 0;          // 0 window, 1 dialog, 2 popup
        QRect rect;            // desk px, host truth
        int caption = 0, radius = 0, z = 0;
        bool focused = false;
        QString state, title, iconKey;
    };
    QVector<DeskWin> m_DeskWindows;
    QSet<QString> m_DeskIconsRequested;
    std::shared_ptr<std::atomic<bool>> m_DeskPollStop;
    // Standing by: the stream stays when the desk has no windows (the
    // "standby" command changes it)
    std::shared_ptr<std::atomic<bool>> m_DeskStandby = std::make_shared<std::atomic<bool>>(false);
    // Window ops go out in order on one thread; moves and resizes of a window
    // coalesce (only the latest is sent) so a drag never queues up.
    struct DeskSender {
        QMutex lock;
        QWaitCondition wake;
        QHash<quint64, QRect> moves;  // adopt: x, y and, when it changes too, w x h
        QHash<quint64, QSize> resizes;
        QVector<std::pair<quint64, QString>> ops;
        std::atomic<bool> stop {false};
    };
    std::shared_ptr<DeskSender> m_DeskSender;
    // Hit tests, on a thread and connection of their own (never behind window ops)
    struct DeskHitTests {
        struct Query { quint64 hwnd; int x; int y; quint64 token; };
        QMutex lock;
        QWaitCondition wake;
        QVector<Query> queue;
        std::atomic<bool> stop {false};
    };
    std::shared_ptr<DeskHitTests> m_DeskHitTests;
    void startDeskPoller();
    void handleDeskLayout(const QJsonObject& layout);
    void sendWindowAction(quint64 hwnd, const QString& op, int x = 0, int y = 0, int w = 0, int h = 0);
    // deskwm's callbacks (ctx = this): host ops, stacking, hit tests, events, logs
    static void deskWindowOp(void* ctx, uint64_t hwnd, const char* op, int32_t x, int32_t y, int32_t w, int32_t h);
    static void deskOrder(void* ctx, const uint64_t* hwnds, size_t count, bool focus);
    static void deskHitTest(void* ctx, uint64_t hwnd, int32_t x, int32_t y, uint64_t token);
    static void deskEvent(void* ctx, const char* json);
    static void deskLog(void* ctx, int32_t level, const char* message);
    static void deskRedraw(void* ctx, uint64_t hwnd);
    bool m_UnexpectedTermination;
    std::atomic<bool> m_WatchNetworkPath = false;
    std::mutex m_NetworkPathMutex;
    QHostAddress m_StreamPeerAddress;
    quint16 m_StreamPeerPort = 0;
    QHostAddress m_StreamLocalAddress;
    int m_StreamInterfaceIndex = -1;
    bool m_Reconnecting = false;
    QThread* m_NetworkPathWatcher = nullptr;
    std::condition_variable m_NetworkPathWatcherCv;
    bool m_NetworkPathWatcherStop = false;
    QThread* m_ReconnectThread = nullptr;
    void* m_ConnectingPlaceholder = nullptr;
    std::atomic<bool> m_DecoderRecreationNeeded = false;
    std::vector<SDL_Event> m_EventsDeferredByReconnect;
    std::atomic<bool> m_NetworkPathChanged = false;
    SdlInputHandler* m_InputHandler;
    int m_MouseEmulationRefCount;
    int m_FlushingWindowEventsRef;
    QStringList m_LaunchWarnings;
    bool m_ShouldExit;

    bool m_AsyncConnectionSuccess;
    int m_PortTestResults;

    int m_ActiveVideoFormat;
    int m_ActiveVideoWidth;
    int m_ActiveVideoHeight;
    int m_ActiveVideoFrameRate;

    OpusMSDecoder* m_OpusDecoder;
    IAudioRenderer* m_AudioRenderer;
    OPUS_MULTISTREAM_CONFIGURATION m_ActiveAudioConfig;
    OPUS_MULTISTREAM_CONFIGURATION m_OriginalAudioConfig;
    int m_AudioSampleCount;
    Uint32 m_DropAudioEndTime;

    Overlay::OverlayManager m_OverlayManager;
    QuickMenu m_QuickMenu;
    // Both clipboards as of the last sync
    qint64 m_ClipboardLocalChangeCount = -1;
    QString m_ClipboardHostSequence;
    bool m_ClipboardSyncInProgress;
    QSharedPointer<QAtomicInt> m_ClipboardHostTextOnly = QSharedPointer<QAtomicInt>::create(0);
    QString m_KeyboardLanguageSent;
    QSharedPointer<QAtomicInt> m_KeyboardLanguageUnsupported = QSharedPointer<QAtomicInt>::create(0);

    static CONNECTION_LISTENER_CALLBACKS k_ConnCallbacks;
    static Session* s_ActiveSession;
    static QSemaphore s_ActiveSessionSemaphore;
};
