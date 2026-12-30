#include "kmt-workload.h"
#include <dwmapi.h>
#include <shellapi.h>
#include <stdint.h>

static HBRUSH brushes[2];
static UINT scroll;

static LRESULT CALLBACK window(HWND hwnd, UINT message, WPARAM w, LPARAM l)
{
    if (message == WM_PAINT) {
        PAINTSTRUCT paint = {};
        HDC dc = BeginPaint(hwnd, &paint);
        RECT client;
        check(GetClientRect(hwnd, &client));
        RECT left = client, right = client;
        left.right = right.left = client.right / 2;
        check(FillRect(dc, &left, brushes[0]) &&
              FillRect(dc, &right, brushes[1]));
        for (UINT row = 0; row < 4; row++) {
            wchar_t text[64];
            wsprintfW(text, L"Thufur desktop row %u", scroll + row);
            RECT line = {16, 16 + static_cast<LONG>(row) * 24,
                         client.right - 16, 40 + static_cast<LONG>(row) * 24};
            check(DrawTextW(dc, text, -1, &line, DT_LEFT | DT_SINGLELINE));
        }
        check(EndPaint(hwnd, &paint));
        return 0;
    }
    if (message == WM_VSCROLL) {
        UINT previous = scroll;
        scroll = HIWORD(w);
        SetScrollPos(hwnd, SB_VERT, static_cast<int>(scroll), TRUE);
        check(GetScrollPos(hwnd, SB_VERT) == static_cast<int>(scroll));
        check(ScrollWindowEx(
                  hwnd, 0,
                  (static_cast<int>(previous) - static_cast<int>(scroll)) * 24,
                  nullptr, nullptr, nullptr, nullptr, SW_INVALIDATE) != ERROR);
        check(InvalidateRect(hwnd, nullptr, FALSE));
        return 0;
    }
    return DefWindowProcW(hwnd, message, w, l);
}

static void messages()
{
    MSG message;
    while (PeekMessageW(&message, nullptr, 0, 0, PM_REMOVE)) {
        TranslateMessage(&message);
        DispatchMessageW(&message);
    }
}

static bool vsync(HMODULE gdi)
{
    auto open = load<decltype(&D3DKMTOpenAdapterFromGdiDisplayName)>(
        gdi, "D3DKMTOpenAdapterFromGdiDisplayName");
    auto wait = load<decltype(&D3DKMTWaitForVerticalBlankEvent)>(
        gdi, "D3DKMTWaitForVerticalBlankEvent");
    auto close = load<decltype(&D3DKMTCloseAdapter)>(gdi, "D3DKMTCloseAdapter");
    LARGE_INTEGER frequency;
    check(QueryPerformanceFrequency(&frequency));
    bool valid = true;
    UINT outputs = 0;
    for (UINT i = 0;; i++) {
        DISPLAY_DEVICEW display = {};
        display.cb = sizeof(display);
        if (!EnumDisplayDevicesW(nullptr, i, &display, 0)) {
            break;
        }
        if (!(display.StateFlags & DISPLAY_DEVICE_ATTACHED_TO_DESKTOP)) {
            continue;
        }
        D3DKMT_OPENADAPTERFROMGDIDISPLAYNAME adapter = {};
        lstrcpynW(adapter.DeviceName, display.DeviceName,
                  ARRAYSIZE(adapter.DeviceName));
        status("vsync-open", open(&adapter));
        D3DKMT_WAITFORVERTICALBLANKEVENT args = {};
        args.hAdapter = adapter.hAdapter;
        args.VidPnSourceId = adapter.VidPnSourceId;
        record("vsync-source", args.VidPnSourceId);
        outputs++;
        DEVMODEW mode = {};
        mode.dmSize = sizeof(mode);
        check(EnumDisplaySettingsExW(display.DeviceName, ENUM_CURRENT_SETTINGS,
                                     &mode, 0));
        check(mode.dmDisplayFrequency > 1);
        status("vsync-first", wait(&args));
        LARGE_INTEGER before, after;
        check(QueryPerformanceCounter(&before));
        LONGLONG previous = before.QuadPart;
        UINT64 shortest = UINT64_MAX, longest = 0, skipped = 0;
        for (UINT frame = 0; frame < 300; frame++) {
            check(wait(&args) >= 0);
            check(QueryPerformanceCounter(&after));
            UINT64 interval = static_cast<UINT64>(after.QuadPart - previous);
            previous = after.QuadPart;
            shortest = interval < shortest ? interval : shortest;
            longest = interval > longest ? interval : longest;
            UINT64 periods =
                (interval * mode.dmDisplayFrequency + frequency.QuadPart / 2) /
                frequency.QuadPart;
            skipped += periods > 1 ? periods - 1 : 0;
        }
        UINT64 actual = static_cast<UINT64>(after.QuadPart - before.QuadPart) *
                        mode.dmDisplayFrequency;
        UINT64 expected = static_cast<UINT64>(frequency.QuadPart) * 300;
        UINT64 error =
            actual > expected ? actual - expected : expected - actual;
        record("vsync-wait-error-ppm", error * 1000000 / expected);
        record("vsync-shortest-us", shortest * 1000000 / frequency.QuadPart);
        record("vsync-longest-us", longest * 1000000 / frequency.QuadPart);
        record("vsync-skipped-periods", skipped);
        D3DKMT_CLOSEADAPTER cleanup = {adapter.hAdapter};
        status("vsync-close", close(&cleanup));
        valid &= error * 100 < expected;
    }
    check(outputs != 0);
    return valid;
}

static bool source(HMODULE gdi, const wchar_t *name,
                   const D3DKMT_OPENADAPTERFROMGDIDISPLAYNAME &adapter)
{
    auto scanline =
        load<decltype(&D3DKMTGetScanLine)>(gdi, "D3DKMTGetScanLine");
    DEVMODEW original = {};
    original.dmSize = sizeof(original);
    check(EnumDisplaySettingsExW(name, ENUM_CURRENT_SETTINGS, &original, 0));
    record("source", adapter.VidPnSourceId);
    record("original-width", original.dmPelsWidth);
    record("original-height", original.dmPelsHeight);
    UINT64 previous = 0;
    DEVMODEW mode = {};
    bool originalListed = false;
    for (UINT i = 0;; i++) {
        DEVMODEW listed = {};
        listed.dmSize = sizeof(listed);
        if (!EnumDisplaySettingsExW(name, i, &listed, 0)) {
            break;
        }
        UINT64 dimensions = (static_cast<UINT64>(listed.dmPelsWidth) << 32) |
                            listed.dmPelsHeight;
        if (dimensions != previous) {
            record("available-mode", dimensions);
            previous = dimensions;
        }
        if (mode.dmSize == 0) {
            mode = listed;
        }
        originalListed |=
            listed.dmPelsWidth == original.dmPelsWidth &&
            listed.dmPelsHeight == original.dmPelsHeight &&
            listed.dmDisplayFrequency == original.dmDisplayFrequency;
    }
    check(mode.dmSize != 0);
    mode.dmFields =
        DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY | DM_BITSPERPEL;
    LONG result =
        ChangeDisplaySettingsExW(name, &mode, nullptr, CDS_FULLSCREEN, nullptr);
    record("mode-result", static_cast<ULONG>(result));
    bool valid = result == DISP_CHANGE_SUCCESSFUL;
    DEVMODEW current = {};
    current.dmSize = sizeof(current);
    valid = valid &&
            EnumDisplaySettingsExW(name, ENUM_CURRENT_SETTINGS, &current, 0) &&
            current.dmPelsWidth == mode.dmPelsWidth &&
            current.dmPelsHeight == mode.dmPelsHeight;
    record("selected-width", current.dmPelsWidth);
    record("selected-height", current.dmPelsHeight);
    UINT low = UINT_MAX, high = 0;
    for (UINT i = 0; valid && i < 16; i++) {
        D3DKMT_GETSCANLINE scan = {};
        scan.hAdapter = adapter.hAdapter;
        scan.VidPnSourceId = adapter.VidPnSourceId;
        NTSTATUS status = scanline(&scan);
        record("scanline-status", static_cast<ULONG>(status));
        record("scanline-sample",
               (static_cast<UINT64>(scan.InVerticalBlank) << 32) |
                   scan.ScanLine);
        valid = status >= 0;
        if (!scan.InVerticalBlank) {
            valid = valid && scan.ScanLine < mode.dmPelsHeight;
            low = scan.ScanLine < low ? scan.ScanLine : low;
            high = scan.ScanLine > high ? scan.ScanLine : high;
        }
        Sleep(2);
    }
    record("scanline-low", low);
    record("scanline-high", high);
    valid = valid && low < high;
    // Restore after failure too, unless a host resize removed the old mode.
    LONG restored = originalListed
                        ? ChangeDisplaySettingsExW(name, &original, nullptr,
                                                   CDS_FULLSCREEN, nullptr)
                        : DISP_CHANGE_SUCCESSFUL;
    record("original-advertised", originalListed);
    record("restore-result", static_cast<ULONG>(restored));
    return valid && restored == DISP_CHANGE_SUCCESSFUL;
}

static void modes(HMODULE gdi)
{
    auto open = load<decltype(&D3DKMTOpenAdapterFromGdiDisplayName)>(
        gdi, "D3DKMTOpenAdapterFromGdiDisplayName");
    auto close = load<decltype(&D3DKMTCloseAdapter)>(gdi, "D3DKMTCloseAdapter");
    D3DKMT_ADAPTERINFO selected = {};
    D3DKMT_HANDLE adapter = open_adapter(gdi, &selected);
    check(selected.NumOfSources != 0);
    UINT visited = 0;
    for (UINT i = 0;; i++) {
        DISPLAY_DEVICEW display = {};
        display.cb = sizeof(display);
        if (!EnumDisplayDevicesW(nullptr, i, &display, 0)) {
            break;
        }
        if (!(display.StateFlags & DISPLAY_DEVICE_ATTACHED_TO_DESKTOP)) {
            continue;
        }
        D3DKMT_OPENADAPTERFROMGDIDISPLAYNAME output = {};
        lstrcpynW(output.DeviceName, display.DeviceName,
                  ARRAYSIZE(output.DeviceName));
        if (open(&output) < 0) {
            continue;
        }
        bool match =
            output.AdapterLuid.LowPart == selected.AdapterLuid.LowPart &&
            output.AdapterLuid.HighPart == selected.AdapterLuid.HighPart;
        bool valid = !match || source(gdi, display.DeviceName, output);
        D3DKMT_CLOSEADAPTER cleanup = {output.hAdapter};
        status("close-output", close(&cleanup));
        check(valid);
        visited += match;
    }
    check(visited == selected.NumOfSources);
    D3DKMT_CLOSEADAPTER cleanup = {adapter};
    status("close", close(&cleanup));
    record("display-mode", 1);
}

extern "C" void mainCRTStartup()
{
    check(SetProcessDPIAware());
    EXECUTION_STATE previous = SetThreadExecutionState(
        ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED);
    check(previous != 0);
    HMODULE shell = LoadLibraryW(L"shell32.dll");
    check(shell != nullptr);
    auto parse =
        load<decltype(&CommandLineToArgvW)>(shell, "CommandLineToArgvW");
    int count = 0;
    wchar_t **arguments = parse(GetCommandLineW(), &count);
    check(arguments && (count == 1 || count == 2));
    bool timingOnly = count == 2 && lstrcmpW(arguments[1], L"vsync") == 0;
    bool latency = count == 2 && lstrcmpW(arguments[1], L"latency") == 0;
    bool modesOnly = count == 2 && lstrcmpW(arguments[1], L"modes") == 0;
    check(count == 1 || timingOnly || latency || modesOnly);
    check(LocalFree(arguments) == nullptr && FreeLibrary(shell));
    HMODULE gdi = LoadLibraryW(L"gdi32.dll");
    check(gdi != nullptr);
    if (modesOnly) {
        modes(gdi);
        check(FreeLibrary(gdi) && SetThreadExecutionState(previous));
        ExitProcess(0);
    }
    record("vsync-phase", 0);
    bool waitValid = latency || vsync(gdi);
    if (timingOnly) {
        check(FreeLibrary(gdi) && SetThreadExecutionState(previous));
        check(waitValid);
        record("vsync-complete", 1);
        ExitProcess(0);
    }
    HMODULE dwm = LoadLibraryW(L"dwmapi.dll");
    check(dwm != nullptr);
    auto enabled = load<decltype(&DwmIsCompositionEnabled)>(
        dwm, "DwmIsCompositionEnabled");
    auto timing = load<decltype(&DwmGetCompositionTimingInfo)>(
        dwm, "DwmGetCompositionTimingInfo");
    auto flush = load<decltype(&DwmFlush)>(dwm, "DwmFlush");
    auto createBrush =
        load<decltype(&CreateSolidBrush)>(gdi, "CreateSolidBrush");
    auto deleteObject = load<decltype(&DeleteObject)>(gdi, "DeleteObject");
    auto flushGdi = load<decltype(&GdiFlush)>(gdi, "GdiFlush");
    BOOL composing = FALSE;
    check(enabled(&composing) == S_OK && composing);
    record("desktop-composition", composing);
    brushes[0] = createBrush(RGB(216, 32, 64));
    brushes[1] = createBrush(RGB(32, 192, 112));
    check(brushes[0] && brushes[1]);
    HINSTANCE instance = GetModuleHandleW(nullptr);
    WNDCLASSW klass = {};
    klass.lpfnWndProc = window;
    klass.hInstance = instance;
    klass.lpszClassName = L"ThufurDesktopProbe";
    check(RegisterClassW(&klass));
    HWND hwnd = CreateWindowExW(
        WS_EX_TOPMOST, klass.lpszClassName, L"Thufur Desktop Acceptance",
        WS_OVERLAPPEDWINDOW | WS_VSCROLL | WS_VISIBLE, 64, 64, 640, 400,
        nullptr, nullptr, instance, nullptr);
    check(hwnd != nullptr && SetScrollRange(hwnd, SB_VERT, 0, 127, TRUE));
    record("desktop-window-created", 1);
    messages();
    check(flushGdi() && flush() == S_OK);
    DWM_TIMING_INFO before = {};
    before.cbSize = sizeof(before);
    check(timing(nullptr, &before) == S_OK);
    record("dwm-ready", 1);
    int origin = GetSystemMetrics(SM_XVIRTUALSCREEN);
    int span = GetSystemMetrics(SM_CXVIRTUALSCREEN) - 640;
    check(span > 0);
    LARGE_INTEGER frequency, started;
    check(QueryPerformanceFrequency(&frequency) &&
          QueryPerformanceCounter(&started));
    for (UINT frame = 0; frame < (latency ? 32u : 120u); frame++) {
        LARGE_INTEGER step, painted, uploaded, composed;
        check(QueryPerformanceCounter(&step));
        int x = origin + static_cast<int>(frame * 19) % span;
        check(SetWindowPos(hwnd, HWND_TOPMOST, x, 64 + (frame % 8) * 4,
                           480 + (frame % 8) * 16, 320 + (frame % 8) * 8,
                           SWP_SHOWWINDOW));
        SendMessageW(hwnd, WM_VSCROLL,
                     MAKEWPARAM(SB_THUMBPOSITION, frame % 128), 0);
        messages();
        check(QueryPerformanceCounter(&painted));
        check(flushGdi() && QueryPerformanceCounter(&uploaded));
        check(flush() == S_OK && QueryPerformanceCounter(&composed));
        if (latency) {
            record("desktop-latency-frame", frame);
            record("desktop-window-us", (painted.QuadPart - step.QuadPart) *
                                            1000000 / frequency.QuadPart);
            record("desktop-upload-us", (uploaded.QuadPart - painted.QuadPart) *
                                            1000000 / frequency.QuadPart);
            record("desktop-compose-us",
                   (composed.QuadPart - uploaded.QuadPart) * 1000000 /
                       frequency.QuadPart);
            if (composed.QuadPart - started.QuadPart >=
                frequency.QuadPart * 15) {
                break;
            }
        }
        if (frame % 30 == 0) {
            record("desktop-frame", frame);
            LARGE_INTEGER now;
            check(QueryPerformanceCounter(&now));
            record("desktop-elapsed-ms",
                   static_cast<UINT>((now.QuadPart - started.QuadPart) * 1000 /
                                     frequency.QuadPart));
        }
    }
    check(SetWindowPos(hwnd, HWND_TOPMOST, origin + 64, 64, 640, 400,
                       SWP_SHOWWINDOW));
    check(InvalidateRect(hwnd, nullptr, FALSE));
    messages();
    check(flushGdi() && flush() == S_OK);
    DWM_TIMING_INFO after = {};
    after.cbSize = sizeof(after);
    check(timing(nullptr, &after) == S_OK);
    record("dwm-frame-before", before.cFrame);
    record("dwm-frame-after", after.cFrame);
    record("dx-present-before", before.cDXPresentConfirmed);
    record("dx-present-after", after.cDXPresentConfirmed);
    record("dx-refresh-before", before.cDXRefresh);
    record("dx-refresh-after", after.cDXRefresh);
    record("dwm-vblank-before", before.qpcVBlank);
    record("dwm-vblank-after", after.qpcVBlank);
    record("dwm-rate-before-numerator", before.rateRefresh.uiNumerator);
    record("dwm-rate-before-denominator", before.rateRefresh.uiDenominator);
    record("dwm-rate-numerator", after.rateRefresh.uiNumerator);
    record("dwm-rate-denominator", after.rateRefresh.uiDenominator);
    // Keep compatibility counters as diagnostics; real swap-chain statistics
    // establish presentation progress. VBlank frequency is checked directly.
    RECT client;
    POINT corner = {};
    check(GetClientRect(hwnd, &client) && ClientToScreen(hwnd, &corner));
    record("client-x", static_cast<UINT>(corner.x));
    record("client-y", static_cast<UINT>(corner.y));
    record("client-width", client.right);
    record("client-height", client.bottom);
    record("desktop-capture-ready", 1);
    for (UINT i = 0; i < (latency ? 0u : 300u); i++) {
        messages();
        Sleep(10);
    }
    record("vsync-phase", 1);
    waitValid = (latency || vsync(gdi)) && waitValid;
    check(DestroyWindow(hwnd) &&
          UnregisterClassW(klass.lpszClassName, instance));
    for (auto brush : brushes) {
        check(deleteObject(brush));
    }
    check(FreeLibrary(gdi) && FreeLibrary(dwm));
    check(SetThreadExecutionState(previous) != 0);
    check(waitValid);
    record("desktop-window", 1);
    ExitProcess(0);
}
