import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { render, screen, waitFor, fireEvent, act } from "@testing-library/react";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(() => Promise.resolve(() => {})),
}));
vi.mock("@tauri-apps/api/app", () => ({ getVersion: () => Promise.resolve("1.2.3") }));
vi.mock("../components/UpdatePanel", () => ({ default: () => null }));

import { invoke } from "@tauri-apps/api/core";
import SettingsPage from "./SettingsPage";
import type { AppSettings, PresetMetadata } from "../lib/tauri";
import type { AppInfo } from "../lib/transport/types";

const invokeMock = vi.mocked(invoke);

function makeSettings(overrides: Partial<AppSettings> = {}): AppSettings {
  return {
    preset: "Fast 1080p30",
    cleanup_mode: "trash",
    launch_at_login: false,
    handbrake_path: "",
    menubar_show_percent: true,
    menubar_show_eta: true,
    menubar_show_queue: true,
    menubar_show_filename: true,
    menubar_show_fps: false,
    notifications_per_file: false,
    notifications_errors_only: false,
    notifications_queue_done: false,
    skip_already_converted: false,
    skip_by_source_media: true,
    watch_skip_marker: ".downloading",
    low_disk_min_gb: 0,
    remote_ram_disk_gb: 0,
    bad_source_action: "trash",
    update_mode: "automatic",
    history_show_duration: true,
    encode_priority: "normal",
    post_convert_webhook_url: "",
    post_convert_webhook_headers: "",
    post_convert_webhook_body: "",
    queue_drained_webhook_url: "",
    queue_drained_webhook_headers: "",
    queue_drained_webhook_body: "",
    hook_path_map: "",
    hook_timeout_seconds: "30",
    ...overrides,
  };
}

// Drives get_platform_capabilities per test. Reset in beforeEach so a test that flips it
// cannot leak the note into an unrelated assertion.
let groupScopedFlag = false;

const META: PresetMetadata = {
  codec: "h265",
  resolution: "1080p",
  quality: "hq",
  preset: "Fast 1080p30",
  device: "apple",
  container: "mp4",
};

/**
 * The inputs mount as soon as `get_settings` lands, but `useSettings` keeps loading after that
 * (`list_handbrake_presets`, then `loadPresetData`), and each arrival re-syncs a draft from the
 * freshly loaded value (`SettingsPage.tsx:60-71`). A test that types before the last of those
 * effects has flushed gets its edit silently overwritten, then fails somewhere unrelated —
 * `presetSuffix` is the last value to land (`useSettings.ts:75`), so waiting for it anchors the
 * whole load. Finding an input with `findBy*` is not enough: that resolves on DOM presence.
 */
async function waitForSettingsToSettle() {
  await waitFor(() =>
    expect(screen.getByPlaceholderText(".{resolution}-{codec}")).toHaveValue(
      ".{resolution}-{codec}",
    ),
  );
}

/**
 * The `fetch` stub a server-head render needs: `isServerHead` swaps `commands` to the HTTP
 * transport, so every load goes through fetch rather than `invoke`. Introduced for the command
 * hook test below rather than retrofitted onto the four older server-head tests, which inline
 * their own variants with test-specific responses.
 */
function serverHeadFetch(
  { settings = {}, info = {} }: { settings?: Partial<AppSettings>; info?: Partial<AppInfo> } = {},
) {
  return vi.fn((path: string, _init?: RequestInit) => {
    if (path === "/api/settings") {
      return Promise.resolve({
        ok: true,
        status: 200,
        json: () => Promise.resolve(makeSettings(settings)),
      });
    }
    if (path === "/api/handbrake/presets") {
      return Promise.resolve({ ok: true, status: 200, json: () => Promise.resolve(["Fast 1080p30"]) });
    }
    if (path === "/api/info") {
      return Promise.resolve({
        ok: true,
        status: 200,
        json: () =>
          Promise.resolve({
            version: "1.2.3",
            head: "server",
            can_pause_process: true,
            auth_required: false,
            browse_roots: [],
            ...info,
          }),
      });
    }
    if (path.includes("/suffix/generate")) {
      return Promise.resolve({ ok: true, status: 200, json: () => Promise.resolve(META) });
    }
    if (path.includes("/suffix")) {
      return Promise.resolve({
        ok: true,
        status: 200,
        json: () => Promise.resolve(".{resolution}-{codec}"),
      });
    }
    return Promise.resolve({ ok: false, status: 404, json: () => Promise.resolve({ error: "not mocked" }) });
  });
}

afterEach(() => {
  // Only ever armed by the server-head version test below (stubEnv/stubGlobal/resetModules) —
  // a no-op otherwise, so it is safe to run unconditionally after every test in this file.
  vi.unstubAllGlobals();
  vi.unstubAllEnvs();
});

beforeEach(() => {
  vi.clearAllMocks();
  groupScopedFlag = false;
  invokeMock.mockImplementation(((cmd: string) => {
    switch (cmd) {
      case "get_settings":
        return Promise.resolve(makeSettings());
      case "list_handbrake_presets":
        return Promise.resolve(["Fast 1080p30"]);
      case "get_preset_suffix":
        return Promise.resolve(".{resolution}-{codec}");
      case "generate_preset_suffix":
        return Promise.resolve(META);
      case "resolve_suffix_template":
        return Promise.resolve(".RESOLVED"); // sentinel proving the preview is backend-computed
      case "update_setting":
      case "set_preset_suffix":
      case "set_command_hook":
        return Promise.resolve(undefined);
      case "get_platform_capabilities":
        return Promise.resolve({
          can_pause_process: true,
          priority_is_group_scoped: groupScopedFlag,
        });
      case "get_command_hooks":
        return Promise.resolve({ postConvert: "", queueDrained: "" });
      default:
        return Promise.reject(new Error(`unexpected invoke: ${cmd}`));
    }
  }) as typeof invoke);
});

function updateCallsFor(key: string) {
  return invokeMock.mock.calls.filter(
    (c) => c[0] === "update_setting" && (c[1] as { key: string }).key === key,
  );
}

/** Desktop head with a given cleanup mode and a literal (already-resolved) suffix. */
function withMode(cleanup_mode: string, suffix: string, meta: PresetMetadata | null = META) {
  invokeMock.mockImplementation(((cmd: string) => {
    switch (cmd) {
      case "get_settings":
        return Promise.resolve(makeSettings({ cleanup_mode }));
      case "list_handbrake_presets":
        return Promise.resolve(["Fast 1080p30"]);
      case "get_preset_suffix":
        return Promise.resolve(suffix);
      case "generate_preset_suffix":
        // null: the metadata fetch fails (unknown FileFormat, broken preset file).
        return meta ? Promise.resolve(meta) : Promise.reject("Preset file cannot be read");
      case "resolve_suffix_template":
        return Promise.resolve(suffix);
      default:
        return Promise.resolve(null);
    }
  }) as typeof invoke);
}

/** Points `invokeMock` at `settings` (same shape as `beforeEach`) and renders `<SettingsPage />`. */
function renderWithSettings(settings: AppSettings) {
  invokeMock.mockImplementation(((cmd: string) => {
    switch (cmd) {
      case "get_settings":
        return Promise.resolve(settings);
      case "list_handbrake_presets":
        return Promise.resolve(["Fast 1080p30"]);
      case "get_preset_suffix":
        return Promise.resolve(".{resolution}-{codec}");
      case "generate_preset_suffix":
        return Promise.resolve(META);
      case "resolve_suffix_template":
        return Promise.resolve(".RESOLVED");
      case "update_setting":
      case "set_preset_suffix":
      case "set_command_hook":
        return Promise.resolve(undefined);
      case "get_platform_capabilities":
        return Promise.resolve({
          can_pause_process: true,
          priority_is_group_scoped: groupScopedFlag,
        });
      case "get_command_hooks":
        return Promise.resolve({ postConvert: "", queueDrained: "" });
      default:
        return Promise.reject(new Error(`unexpected invoke: ${cmd}`));
    }
  }) as typeof invoke);
  render(<SettingsPage />);
}

describe("SettingsPage", () => {
  // Desktop's own "Updates" version label was replaced by `<UpdatePanel />` (mocked to null
  // above), which sources the version from useUpdate()/getUpdateState() instead — that path is
  // pinned by UpdatePanel.test.tsx, not here. getAppInfo() still drives SettingsPage's OWN
  // version display, but only on the server head (no UpdatePanel there), so that's what this
  // pins now. Same resetModules/stubEnv approach as events.test.ts's server-head suite: isServerHead
  // is a module-level const, so the env must be stubbed and the module graph reloaded fresh.
  it("renders the app version from getAppInfo() on the server head, next to a releases link (its only version display, since there's no UpdatePanel there)", async () => {
    vi.stubEnv("VITE_HEAD", "server");
    const fetchMock = vi.fn((path: string) => {
      if (path === "/api/info") {
        return Promise.resolve({
          ok: true,
          status: 200,
          json: () =>
            Promise.resolve({
              version: "1.2.3",
              head: "server",
              can_pause_process: true,
              auth_required: false,
              browse_roots: [],
            }),
        });
      }
      if (path === "/api/settings") {
        return Promise.resolve({ ok: true, status: 200, json: () => Promise.resolve(makeSettings()) });
      }
      if (path === "/api/handbrake/presets") {
        return Promise.resolve({ ok: true, status: 200, json: () => Promise.resolve(["Fast 1080p30"]) });
      }
      if (path.includes("/suffix/generate")) {
        return Promise.resolve({ ok: true, status: 200, json: () => Promise.resolve(META) });
      }
      if (path.includes("/suffix")) {
        return Promise.resolve({
          ok: true,
          status: 200,
          json: () => Promise.resolve(".{resolution}-{codec}"),
        });
      }
      return Promise.resolve({ ok: false, status: 404, json: () => Promise.resolve({ error: "not mocked" }) });
    });
    vi.stubGlobal("fetch", fetchMock);
    vi.resetModules();

    const { default: FreshSettingsPage } = await import("./SettingsPage");
    render(<FreshSettingsPage />);

    expect(await screen.findByText("v1.2.3")).toBeInTheDocument();

    // The server head never checks for updates, so this link is the deployment's only route to
    // "is there anything newer than what I redeployed?" — unlike the desktop head, it cannot be
    // gated on an available update, and must not silently disappear.
    const link = screen.getByRole("link", { name: /release notes/i });
    expect(link).toHaveAttribute("href", "https://github.com/rhurling/convertbar/releases");
    expect(link).toHaveAttribute("target", "_blank");
  });

  it("does not write the HandBrakeCLI path per edit; commits on blur", async () => {
    render(<SettingsPage onHbPathChanged={() => {}} />);
    const input = await screen.findByPlaceholderText(
      "/usr/local/bin/HandBrakeCLI",
    );
    await waitForSettingsToSettle();

    // Two edits reflect immediately (draft) with no write yet.
    fireEvent.change(input, { target: { value: "/new" } });
    fireEvent.change(input, { target: { value: "/new/hb" } });
    expect(input).toHaveValue("/new/hb");
    expect(updateCallsFor("handbrake_path")).toHaveLength(0);

    fireEvent.blur(input);

    await waitFor(() =>
      expect(updateCallsFor("handbrake_path")).toHaveLength(1),
    );
    expect(invokeMock).toHaveBeenCalledWith("update_setting", {
      key: "handbrake_path",
      value: "/new/hb",
    });
  });

  it("does not write the skip marker per edit; commits on blur", async () => {
    render(<SettingsPage />);
    const input = await screen.findByPlaceholderText(".downloading");
    await waitForSettingsToSettle();

    fireEvent.change(input, { target: { value: ".pa" } });
    fireEvent.change(input, { target: { value: ".part" } });
    expect(updateCallsFor("watch_skip_marker")).toHaveLength(0);

    fireEvent.blur(input);

    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("update_setting", {
        key: "watch_skip_marker",
        value: ".part",
      }),
    );
  });

  it("does not write the low-disk threshold per keystroke; commits on blur", async () => {
    render(<SettingsPage />);
    // Disambiguated by label, not role: the Hooks section added its own number input (timeout).
    const input = await screen.findByLabelText(
      /pause when destination free space is low/i,
    );
    await waitForSettingsToSettle();
    fireEvent.change(input, { target: { value: "2" } });
    fireEvent.change(input, { target: { value: "2.5" } });
    expect(updateCallsFor("low_disk_min_gb")).toHaveLength(0);

    fireEvent.blur(input);

    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("update_setting", {
        key: "low_disk_min_gb",
        value: "2.5",
      }),
    );
  });

  describe("the RAM disk for remote jobs", () => {
    const LABEL = /ram disk for remote jobs/i;
    const REMOTE = {
      remote_roots: [{ host: "unraid", dir: "/mnt/user/DATA" }],
      remote_ram_disk_max_gb: 16,
    };

    async function renderOnServer(info: Partial<AppInfo>, settings: Partial<AppSettings> = {}) {
      const fetchMock = serverHeadFetch({ info, settings });
      vi.stubEnv("VITE_HEAD", "server");
      vi.stubGlobal("fetch", fetchMock);
      vi.resetModules();
      const { default: ServerPage } = await import("./SettingsPage");
      render(<ServerPage />);
      await waitForSettingsToSettle();
      // The version arrives with the same answer as the roots and the largest size.
      await screen.findByText(/1\.2\.3/);
      return fetchMock;
    }

    it("shows the size, which jobs use it, and saves on blur", async () => {
      const fetchMock = await renderOnServer(REMOTE, { remote_ram_disk_gb: 4 });
      const input = screen.getByLabelText(LABEL);
      expect(input).toHaveValue(4);
      expect(screen.getByText(/up to about half this size/i)).toBeInTheDocument();
      expect(screen.queryByText(/counts as 16 GB/i)).not.toBeInTheDocument();

      fireEvent.change(input, { target: { value: "2.5" } });
      const writes = () =>
        fetchMock.mock.calls.filter(([path]) => path === "/api/settings/remote_ram_disk_gb");
      expect(writes()).toHaveLength(0);
      fireEvent.blur(input);
      await waitFor(() => expect(writes()).toHaveLength(1));
      expect(writes()[0][1]).toMatchObject({
        method: "PUT",
        body: JSON.stringify({ value: "2.5" }),
      });
    });

    it("says when the size is over what this machine allows", async () => {
      await renderOnServer(REMOTE, { remote_ram_disk_gb: 40 });
      expect(screen.getByText(/counts as 16 GB/i)).toBeInTheDocument();
    });

    it.each([
      ["without remote roots", { ...REMOTE, remote_roots: [] }],
      ["where no RAM disk can be made", { ...REMOTE, remote_ram_disk_max_gb: 0 }],
    ])("is not there %s", async (_case, info) => {
      await renderOnServer(info);
      expect(screen.queryByLabelText(LABEL)).not.toBeInTheDocument();
    });

    it("is never there on the desktop", async () => {
      render(<SettingsPage />);
      await waitForSettingsToSettle();
      expect(screen.queryByLabelText(LABEL)).not.toBeInTheDocument();
    });
  });

  it("does not persist the suffix per edit; commits on blur", async () => {
    render(<SettingsPage />);
    const input = await screen.findByPlaceholderText(".{resolution}-{codec}");
    await waitForSettingsToSettle();

    fireEvent.change(input, { target: { value: ".h" } });
    fireEvent.change(input, { target: { value: ".hevc" } });
    expect(
      invokeMock.mock.calls.filter((c) => c[0] === "set_preset_suffix"),
    ).toHaveLength(0);

    fireEvent.blur(input);

    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("set_preset_suffix", {
        preset: "Fast 1080p30",
        suffix: ".hevc",
      }),
    );
  });

  it("commits every unblurred draft when the page unmounts", async () => {
    // Commit-on-blur alone loses data: crossing the 1300px layout breakpoint remounts this page
    // (browser zoom crosses it without touching the window), and an unmount fires no `blur`, so
    // a typed-but-unblurred value was silently discarded with no warning.
    const { unmount } = render(<SettingsPage onHbPathChanged={() => {}} />);
    const hbInput = await screen.findByPlaceholderText("/usr/local/bin/HandBrakeCLI");

    // Measured: without this, CPU contention reset hbDraft to "" right after the first change
    // below, so commitHbPath's equality guard saw no diff and wrote nothing — while the three
    // later edits survived, making the failure look like it was about handbrake_path alone.
    await waitForSettingsToSettle();

    fireEvent.change(hbInput, { target: { value: "/new/hb" } });
    fireEvent.change(screen.getByPlaceholderText(".downloading"), {
      target: { value: ".part" },
    });
    fireEvent.change(
      screen.getByLabelText(/pause when destination free space is low/i),
      { target: { value: "2.5" } },
    );
    fireEvent.change(screen.getByPlaceholderText(".{resolution}-{codec}"), {
      target: { value: ".hevc" },
    });

    unmount();

    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith("update_setting", {
        key: "handbrake_path",
        value: "/new/hb",
      });
      expect(invokeMock).toHaveBeenCalledWith("update_setting", {
        key: "watch_skip_marker",
        value: ".part",
      });
      expect(invokeMock).toHaveBeenCalledWith("update_setting", {
        key: "low_disk_min_gb",
        value: "2.5",
      });
      expect(invokeMock).toHaveBeenCalledWith("set_preset_suffix", {
        preset: "Fast 1080p30",
        suffix: ".hevc",
      });
    });
  });

  it("writes nothing when it unmounts before settings have loaded", async () => {
    // Until get_settings lands, every draft holds a placeholder ("" for the paths, "0" for the
    // threshold). A commit-on-unmount that fired anyway would persist those over the user's
    // stored values — an unmount during the initial load must write nothing at all.
    // get_platform_capabilities is the read-only getAppInfo() effect (runs independently of
    // settings loading), not a write, so it's allowed here alongside get_settings.
    invokeMock.mockImplementation(((cmd: string) => {
      if (cmd === "get_settings") return new Promise(() => {}); // never resolves
      if (cmd === "get_platform_capabilities") {
        return Promise.resolve({ can_pause_process: true, priority_is_group_scoped: false });
      }
      return Promise.reject(new Error(`unexpected invoke: ${cmd}`));
    }) as typeof invoke);

    const { unmount } = render(<SettingsPage onHbPathChanged={() => {}} />);
    expect(await screen.findByText("Loading settings...")).toBeInTheDocument();

    unmount();

    expect(invokeMock.mock.calls.map((c) => c[0]).sort()).toEqual(
      ["get_platform_capabilities", "get_settings"].sort(),
    );
  });

  it("switches the bad-source action to permanent deletion", async () => {
    render(<SettingsPage />);
    const radio = await screen.findByLabelText(/delete bad source files permanently/i);
    fireEvent.click(radio);

    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("update_setting", {
        key: "bad_source_action",
        value: "delete",
      }),
    );
  });

  it("renders the suffix preview from the backend resolver, not a JS copy", async () => {
    render(<SettingsPage />);
    // The JS copy would compute ".1080p-h265"; the backend sentinel proves delegation.
    await waitFor(() =>
      expect(screen.getByText("vacation.RESOLVED.mp4")).toBeInTheDocument(),
    );
  });

  it("ignores a stale suffix-preview resolve that lands after a newer edit", async () => {
    // N1: the debounce cancels the pending *timer*, but an already-fired resolve invoke is
    // not generation-checked — a slow older resolve must not overwrite a newer draft's preview.
    const resolvers: Array<{ template: string; resolve: (v: string) => void }> = [];
    invokeMock.mockImplementation(((cmd: string, args?: { template?: string }) => {
      switch (cmd) {
        case "get_settings":
          return Promise.resolve(makeSettings());
        case "list_handbrake_presets":
          return Promise.resolve(["Fast 1080p30"]);
        case "get_preset_suffix":
          return Promise.resolve(".{resolution}-{codec}");
        case "generate_preset_suffix":
          return Promise.resolve(META);
        case "resolve_suffix_template":
          return new Promise<string>((resolve) =>
            resolvers.push({ template: args!.template!, resolve }),
          );
        case "set_preset_suffix":
          return Promise.resolve(undefined);
        default:
          return Promise.reject(new Error(`unexpected invoke: ${cmd}`));
      }
    }) as typeof invoke);

    render(<SettingsPage />);
    const input = await screen.findByPlaceholderText(".{resolution}-{codec}");

    // Settle the initial debounced preview so its resolve can't confuse the assertions.
    await waitFor(() =>
      expect(resolvers.some((r) => r.template === ".{resolution}-{codec}")).toBe(true),
    );
    await act(async () => {
      resolvers.find((r) => r.template === ".{resolution}-{codec}")!.resolve(".INITIAL");
    });
    await screen.findByText("vacation.INITIAL.mp4");

    // Edit to A, let its debounced resolve fire (left pending).
    fireEvent.change(input, { target: { value: ".AAA" } });
    await waitFor(() => expect(resolvers.some((r) => r.template === ".AAA")).toBe(true));
    // Edit to B, let its debounced resolve fire (left pending).
    fireEvent.change(input, { target: { value: ".BBB" } });
    await waitFor(() => expect(resolvers.some((r) => r.template === ".BBB")).toBe(true));

    // Newer (B) resolves first, older (A) resolves late — A must not clobber the preview.
    await act(async () => {
      resolvers.find((r) => r.template === ".BBB")!.resolve(".RESOLVED_B");
    });
    await act(async () => {
      resolvers.find((r) => r.template === ".AAA")!.resolve(".RESOLVED_A");
    });

    expect(screen.getByText("vacation.RESOLVED_B.mp4")).toBeInTheDocument();
    expect(screen.queryByText("vacation.RESOLVED_A.mp4")).not.toBeInTheDocument();
  });

  it("offers three cleanup modes on desktop", async () => {
    render(<SettingsPage />);

    expect(await screen.findByLabelText("Move original to Trash")).toBeInTheDocument();
    expect(screen.getByLabelText("Delete original permanently")).toBeInTheDocument();
    expect(screen.getByLabelText("Keep both files")).toBeInTheDocument();
  });

  it("writes cleanup_mode=keep when Keep is chosen", async () => {
    render(<SettingsPage />);

    fireEvent.click(await screen.findByLabelText("Keep both files"));

    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("update_setting", {
        key: "cleanup_mode",
        value: "keep",
      }),
    );
  });

  it("hides the Trash option on the server head", async () => {
    // A headless deployment has no Trash, and the `trash` crate litters .Trash-<uid>
    // directories on the NAS mounts these servers run against.
    vi.stubEnv("VITE_HEAD", "server");
    const fetchMock = vi.fn((path: string) => {
      if (path === "/api/settings") {
        return Promise.resolve({ ok: true, status: 200, json: () => Promise.resolve(makeSettings()) });
      }
      if (path === "/api/handbrake/presets") {
        return Promise.resolve({ ok: true, status: 200, json: () => Promise.resolve(["Fast 1080p30"]) });
      }
      if (path === "/api/info") {
        return Promise.resolve({
          ok: true,
          status: 200,
          json: () =>
            Promise.resolve({
              version: "1.2.3",
              head: "server",
              can_pause_process: true,
              auth_required: false,
              browse_roots: [],
            }),
        });
      }
      if (path.includes("/suffix/generate")) {
        return Promise.resolve({ ok: true, status: 200, json: () => Promise.resolve(META) });
      }
      if (path.includes("/suffix")) {
        return Promise.resolve({ ok: true, status: 200, json: () => Promise.resolve("-conv") });
      }
      return Promise.resolve({ ok: false, status: 404, json: () => Promise.resolve({ error: "not mocked" }) });
    });
    vi.stubGlobal("fetch", fetchMock);
    vi.resetModules();

    const { default: FreshSettingsPage } = await import("./SettingsPage");
    render(<FreshSettingsPage />);

    expect(await screen.findByLabelText("Delete original permanently")).toBeInTheDocument();
    expect(screen.getByLabelText("Keep both files")).toBeInTheDocument();
    expect(screen.queryByLabelText("Move original to Trash")).not.toBeInTheDocument();
  });

  it("offers the history duration toggle on the server head, where it matters most", async () => {
    // Unlike the menu bar and notification groups, this one is deliberately NOT wrapped in
    // !isServerHead: the Docker web UI is the feature's primary audience. Asserting on the
    // desktop render would pass even if it were gated to desktop only.
    vi.stubEnv("VITE_HEAD", "server");
    const fetchMock = vi.fn((path: string) => {
      if (path === "/api/settings") {
        return Promise.resolve({ ok: true, status: 200, json: () => Promise.resolve(makeSettings()) });
      }
      if (path === "/api/handbrake/presets") {
        return Promise.resolve({ ok: true, status: 200, json: () => Promise.resolve(["Fast 1080p30"]) });
      }
      if (path === "/api/info") {
        return Promise.resolve({
          ok: true,
          status: 200,
          json: () =>
            Promise.resolve({
              version: "1.2.3",
              head: "server",
              can_pause_process: true,
              auth_required: false,
              browse_roots: [],
            }),
        });
      }
      if (path.includes("/suffix/generate")) {
        return Promise.resolve({ ok: true, status: 200, json: () => Promise.resolve(META) });
      }
      if (path.includes("/suffix")) {
        return Promise.resolve({ ok: true, status: 200, json: () => Promise.resolve("-conv") });
      }
      return Promise.resolve({ ok: false, status: 404, json: () => Promise.resolve({ error: "not mocked" }) });
    });
    vi.stubGlobal("fetch", fetchMock);
    vi.resetModules();

    const { default: FreshSettingsPage } = await import("./SettingsPage");
    render(<FreshSettingsPage />);

    expect(await screen.findByLabelText("Show processing time")).toBeInTheDocument();
  });

  it("writes history_show_duration=false when the toggle is unchecked", async () => {
    // Presence is not wiring. Without this, a checkbox bound to the wrong key — or one
    // sending String(!e.target.checked) — ships silently: the Rust side's writable test
    // proves the backend accepts the key, not that the UI sends it.
    render(<SettingsPage />);

    fireEvent.click(await screen.findByLabelText("Show processing time"));

    await waitFor(() =>
      expect(updateCallsFor("history_show_duration")).toHaveLength(1),
    );
    expect(
      (updateCallsFor("history_show_duration")[0][1] as { value: string }).value,
    ).toBe("false");
  });

  it("warns only when keep is selected AND the resolved suffix is empty", async () => {
    const warning = /cannot keep the original/i;

    // An empty resolved suffix comes from resolve_suffix_template returning "".
    withMode("keep", "-conv");
    const a = render(<SettingsPage />);
    expect(await screen.findByLabelText("Keep both files")).toBeInTheDocument();
    // Anchor on the resolved preview so the 250ms debounce has definitely settled before
    // asserting the warning's absence — otherwise this checks the still-empty initial state.
    await waitFor(() => expect(screen.getByText("vacation-conv.mp4")).toBeInTheDocument());
    expect(screen.queryByText(warning)).not.toBeInTheDocument();
    a.unmount();

    withMode("delete", "");
    const b = render(<SettingsPage />);
    expect(await screen.findByLabelText("Keep both files")).toBeInTheDocument();
    await waitFor(() => expect(screen.getByText("vacation.mp4")).toBeInTheDocument());
    expect(screen.queryByText(warning)).not.toBeInTheDocument();
    b.unmount();

    // Only the combination warns — the setting alone or the empty suffix alone must not.
    withMode("keep", "");
    render(<SettingsPage />);
    expect(await screen.findByText(warning)).toBeInTheDocument();
  });

  it("names outputs and in-place files by the preset's container, not always mp4", async () => {
    // HandBrake writes the container named by the output's extension, which now comes from the
    // preset (ADR 0004): under an MKV preset the outputs are .mkv, and it is .mkv sources that
    // are replaced in place. A preview still saying .mp4 would describe files that never appear.
    withMode("delete", "", { ...META, container: "mkv" });
    render(<SettingsPage />);

    await waitFor(() => expect(screen.getByText("vacation.mkv")).toBeInTheDocument());
    expect(screen.getByText(/mkv files are re-encoded in place/i)).toBeInTheDocument();
    expect(screen.queryByText(/mp4/i)).not.toBeInTheDocument();
  });

  it("does not guess which originals are replaced in place when the preset's container is unknown", async () => {
    // A failed metadata fetch leaves the container unknown. Saying "mp4 files are re-encoded in
    // place" then would tell a user of an MKV preset that their .mkv originals are safe.
    withMode("delete", "", null);
    render(<SettingsPage />);

    expect(
      await screen.findByText(/files already in the preset's container are re-encoded in place/i),
    ).toBeInTheDocument();
    expect(screen.queryByText(/mp4 files are re-encoded/i)).not.toBeInTheDocument();
  });

  it("does not call a whitespace-only suffix in-place — the engine only treats the exactly-empty one that way", async () => {
    // A " " suffix produces `vacation .mp4`, a path distinct from the source, so nothing is
    // re-encoded in place and nothing is blocked under keep: those jobs queue and run fine.
    // Warning on `.trim() === ""` told the user their files would be skipped when they would
    // not be, and claimed the skip-by-suffix shortcut was off when a non-empty suffix keeps it
    // on (`stem.ends_with(suffix)` in queue_ops).
    withMode("keep", " ");
    render(<SettingsPage />);

    expect(await screen.findByLabelText("Keep both files")).toBeInTheDocument();
    // Anchor on the resolved preview so the 250ms debounce has settled before asserting absence.
    await waitFor(() => expect(screen.getByText("vacation .mp4")).toBeInTheDocument());
    expect(screen.queryByText(/re-encoded in place/i)).not.toBeInTheDocument();
    expect(screen.queryByText(/cannot keep the original/i)).not.toBeInTheDocument();
  });

  it("offers Trash as a remedy for a keep-blocked in-place job on desktop", async () => {
    // Only `keep` blocks an in-place job (queue_ops.rs) — Trash permits it, routing the source
    // to the OS Trash where it stays recoverable. Naming Delete as the sole way out pushed
    // desktop users into permanent deletion for a job the recoverable mode would have run.
    withMode("keep", "");
    render(<SettingsPage />);

    const warning = await screen.findByText(/cannot keep the original/i);
    expect(warning.textContent).toMatch(/Trash/);
  });

  it("does not offer Trash as that remedy on the server head, which has no Trash mode", async () => {
    // The mirror of the desktop case: the server head deliberately hides the Trash radio
    // (DeleteDisposer, .Trash-<uid> on NAS mounts), so naming it here would send the user
    // looking for a setting that is not on their screen.
    vi.stubEnv("VITE_HEAD", "server");
    const fetchMock = vi.fn((path: string) => {
      if (path === "/api/settings") {
        return Promise.resolve({
          ok: true,
          status: 200,
          json: () => Promise.resolve(makeSettings({ cleanup_mode: "keep" })),
        });
      }
      if (path === "/api/handbrake/presets") {
        return Promise.resolve({ ok: true, status: 200, json: () => Promise.resolve(["Fast 1080p30"]) });
      }
      if (path === "/api/info") {
        return Promise.resolve({
          ok: true,
          status: 200,
          json: () =>
            Promise.resolve({
              version: "1.2.3",
              head: "server",
              can_pause_process: true,
              auth_required: false,
              browse_roots: [],
            }),
        });
      }
      if (path.includes("/suffix/generate")) {
        return Promise.resolve({ ok: true, status: 200, json: () => Promise.resolve(META) });
      }
      if (path.includes("/suffix")) {
        return Promise.resolve({ ok: true, status: 200, json: () => Promise.resolve("") });
      }
      return Promise.resolve({ ok: false, status: 404, json: () => Promise.resolve({ error: "not mocked" }) });
    });
    vi.stubGlobal("fetch", fetchMock);
    vi.resetModules();

    const { default: FreshSettingsPage } = await import("./SettingsPage");
    render(<FreshSettingsPage />);

    const warning = await screen.findByText(/cannot keep the original/i);
    expect(warning.textContent).not.toMatch(/Trash/);
    expect(warning.textContent).toMatch(/Delete/);
  });

  it("writes the chosen encode priority", async () => {
    render(<SettingsPage onHbPathChanged={() => {}} />);

    const idle = await screen.findByLabelText(/run only with cpu nothing else wants/i);
    fireEvent.click(idle);

    await waitFor(() => expect(updateCallsFor("encode_priority")).toHaveLength(1));
    expect(
      (updateCallsFor("encode_priority")[0][1] as { value: string }).value,
    ).toBe("idle");
  });

  it("checks only the radio matching the loaded encode priority", async () => {
    invokeMock.mockImplementation(((cmd: string) => {
      switch (cmd) {
        case "get_settings":
          return Promise.resolve(makeSettings({ encode_priority: "low" }));
        case "list_handbrake_presets":
          return Promise.resolve(["Fast 1080p30"]);
        case "get_preset_suffix":
          return Promise.resolve(".{resolution}-{codec}");
        case "generate_preset_suffix":
          return Promise.resolve(META);
        case "resolve_suffix_template":
          return Promise.resolve(".RESOLVED");
        case "update_setting":
        case "set_preset_suffix":
          return Promise.resolve(undefined);
        case "get_platform_capabilities":
          return Promise.resolve({
            can_pause_process: true,
            priority_is_group_scoped: groupScopedFlag,
          });
        default:
          return Promise.reject(new Error(`unexpected invoke: ${cmd}`));
      }
    }) as typeof invoke);

    render(<SettingsPage onHbPathChanged={() => {}} />);

    const normal = await screen.findByLabelText(/compete equally with other apps/i);
    const low = await screen.findByLabelText(/yield to other apps when the cpu is busy/i);
    const idle = await screen.findByLabelText(/run only with cpu nothing else wants/i);

    expect(low).toBeChecked();
    expect(normal).not.toBeChecked();
    expect(idle).not.toBeChecked();
  });

  it("shows the Linux caveat only when priority is group-scoped", async () => {
    // The setting is offered on Linux rather than hidden — autogrouping can be disabled, and a
    // process with no cpu controller on its path does get real host-wide nice — so the note is
    // what keeps it honest for the users where it does nothing.
    groupScopedFlag = true;
    render(<SettingsPage onHbPathChanged={() => {}} />);
    expect(await screen.findByText(/--cpu-shares/)).toBeInTheDocument();
  });

  it("shows no caveat where priority works normally", async () => {
    groupScopedFlag = false;
    render(<SettingsPage onHbPathChanged={() => {}} />);
    // Await the control itself so the assertion cannot pass merely because nothing has
    // rendered yet — the failure mode a bare queryBy would hide.
    await screen.findByLabelText(/run only with cpu nothing else wants/i);
    expect(screen.queryByText(/--cpu-shares/)).not.toBeInTheDocument();
  });

  it("renders the webhook url for both trigger points", async () => {
    renderWithSettings(
      makeSettings({
        post_convert_webhook_url: "http://a/",
        queue_drained_webhook_url: "http://b/",
      }),
    );
    // Waits out the same late-arriving-draft-sync race waitForSettingsToSettle documents above:
    // adding the command-hook fetch effect gave this field one more render cycle to land in.
    await waitForSettingsToSettle();
    expect(await screen.findByLabelText(/after each conversion.*url/i)).toHaveValue("http://a/");
    expect(screen.getByLabelText(/when the queue finishes.*url/i)).toHaveValue("http://b/");
  });

  it("shows both command hook fields on the desktop head", async () => {
    // queue_drained is the more important of the two triggers (a library rescan once per
    // batch, the driving use case), so both must be individually configurable, not just
    // post_convert.
    renderWithSettings(makeSettings());
    expect(
      await screen.findByLabelText(/command to run after each conversion/i),
    ).toBeInTheDocument();
    expect(
      screen.getByLabelText(/command to run when the queue finishes/i),
    ).toBeInTheDocument();
  });

  it("does not render either command hook field on the server head", async () => {
    // Absent, not disabled and not read-only: the server head cannot serve the value, so a
    // field that always renders empty would read as a bug.
    //
    // stubEnv + a fetch stub, the same mechanism as this file's other four server-head tests,
    // NOT vi.doMock("../lib/head"): doMock has no teardown here (afterEach only calls
    // vi.unstubAllEnvs/Globals), so it would leave the module registry pointing at a
    // permanently server-head `../lib/head` for anything added after it.
    vi.stubEnv("VITE_HEAD", "server");
    vi.stubGlobal("fetch", serverHeadFetch());
    vi.resetModules();
    const { default: ServerSettingsPage } = await import("./SettingsPage");
    render(<ServerSettingsPage />);
    const note = await screen.findByText(/set by environment variable/i);
    expect(note.textContent).toMatch(/CONVERTBAR_POST_CONVERT_COMMAND/);
    expect(note.textContent).toMatch(/CONVERTBAR_QUEUE_DRAINED_COMMAND/);
    expect(screen.queryByLabelText(/command to run/i)).not.toBeInTheDocument();
  });

  it("warns that path mapping does not apply to the command hook", async () => {
    renderWithSettings(makeSettings());
    expect(await screen.findByText(/applies to webhooks only/i)).toBeInTheDocument();
  });

  it("writes the timeout setting on blur", async () => {
    renderWithSettings(makeSettings());
    const input = await screen.findByLabelText(/timeout/i);
    fireEvent.change(input, { target: { value: "60" } });
    fireEvent.blur(input);
    await waitFor(() => expect(updateCallsFor("hook_timeout_seconds")).toHaveLength(1));
    expect(invokeMock).toHaveBeenCalledWith("update_setting", {
      key: "hook_timeout_seconds",
      value: "60",
    });
  });

  it("does not write a webhook field per edit; commits on blur", async () => {
    // Same commit-on-blur guarantee as watch_skip_marker, extended to the new hook fields — a
    // URL typed character by character must not fire one write per keystroke.
    renderWithSettings(makeSettings());
    const input = await screen.findByLabelText(/after each conversion.*url/i);

    fireEvent.change(input, { target: { value: "http://a" } });
    fireEvent.change(input, { target: { value: "http://a.example/" } });
    expect(updateCallsFor("post_convert_webhook_url")).toHaveLength(0);

    fireEvent.blur(input);

    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("update_setting", {
        key: "post_convert_webhook_url",
        value: "http://a.example/",
      }),
    );
  });

  function withCommandHooks(postConvert: string, queueDrained: string) {
    invokeMock.mockImplementation(((cmd: string) => {
      switch (cmd) {
        case "get_settings":
          return Promise.resolve(makeSettings());
        case "list_handbrake_presets":
          return Promise.resolve(["Fast 1080p30"]);
        case "get_preset_suffix":
          return Promise.resolve(".{resolution}-{codec}");
        case "generate_preset_suffix":
          return Promise.resolve(META);
        case "resolve_suffix_template":
          return Promise.resolve(".RESOLVED");
        case "get_command_hooks":
          return Promise.resolve({ postConvert, queueDrained });
        case "update_setting":
        case "set_preset_suffix":
        case "set_command_hook":
          return Promise.resolve(undefined);
        case "get_platform_capabilities":
          return Promise.resolve({
            can_pause_process: true,
            priority_is_group_scoped: groupScopedFlag,
          });
        default:
          return Promise.reject(new Error(`unexpected invoke: ${cmd}`));
      }
    }) as typeof invoke);
  }

  it("writes the post-convert command via set_command_hook on blur, not per keystroke", async () => {
    // Distinct initial values for the two triggers so a swapped binding would also show up as
    // the wrong field displaying the wrong starting value, not just the wrong trigger on write.
    withCommandHooks("/post-convert-original.sh", "/queue-drained-original.sh");

    render(<SettingsPage />);
    const input = await screen.findByLabelText(/command to run after each conversion/i);
    await waitFor(() => expect(input).toHaveValue("/post-convert-original.sh"));

    fireEvent.change(input, { target: { value: "/new.sh" } });
    expect(
      invokeMock.mock.calls.filter((c) => c[0] === "set_command_hook"),
    ).toHaveLength(0);

    fireEvent.blur(input);

    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("set_command_hook", {
        trigger: "post_convert",
        command: "/new.sh",
      }),
    );
    // Guards the obvious copy-paste bug: both fields wired to the same trigger.
    expect(invokeMock).not.toHaveBeenCalledWith("set_command_hook", {
      trigger: "queue_drained",
      command: "/new.sh",
    });
  });

  it("writes the queue-drained command via set_command_hook on blur, not per keystroke", async () => {
    withCommandHooks("/post-convert-original.sh", "/queue-drained-original.sh");

    render(<SettingsPage />);
    const input = await screen.findByLabelText(/command to run when the queue finishes/i);
    await waitFor(() => expect(input).toHaveValue("/queue-drained-original.sh"));

    fireEvent.change(input, { target: { value: "/new.sh" } });
    expect(
      invokeMock.mock.calls.filter((c) => c[0] === "set_command_hook"),
    ).toHaveLength(0);

    fireEvent.blur(input);

    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("set_command_hook", {
        trigger: "queue_drained",
        command: "/new.sh",
      }),
    );
    // Guards the obvious copy-paste bug: both fields wired to the same trigger.
    expect(invokeMock).not.toHaveBeenCalledWith("set_command_hook", {
      trigger: "post_convert",
      command: "/new.sh",
    });
  });

  it("retries a command-hook write on the next blur after a rejected set_command_hook, instead of believing it saved", async () => {
    const consoleError = vi.spyOn(console, "error").mockImplementation(() => {});
    let failNext = true;
    invokeMock.mockImplementation(((cmd: string) => {
      switch (cmd) {
        case "get_settings":
          return Promise.resolve(makeSettings());
        case "list_handbrake_presets":
          return Promise.resolve(["Fast 1080p30"]);
        case "get_preset_suffix":
          return Promise.resolve(".{resolution}-{codec}");
        case "generate_preset_suffix":
          return Promise.resolve(META);
        case "resolve_suffix_template":
          return Promise.resolve(".RESOLVED");
        case "get_command_hooks":
          return Promise.resolve({ postConvert: "/original.sh", queueDrained: "" });
        case "set_command_hook":
          if (failNext) {
            failNext = false;
            return Promise.reject(new Error("boom"));
          }
          return Promise.resolve(undefined);
        case "update_setting":
        case "set_preset_suffix":
          return Promise.resolve(undefined);
        case "get_platform_capabilities":
          return Promise.resolve({
            can_pause_process: true,
            priority_is_group_scoped: groupScopedFlag,
          });
        default:
          return Promise.reject(new Error(`unexpected invoke: ${cmd}`));
      }
    }) as typeof invoke);

    render(<SettingsPage />);
    const input = await screen.findByLabelText(/command to run after each conversion/i);
    await waitFor(() => expect(input).toHaveValue("/original.sh"));

    fireEvent.change(input, { target: { value: "/new.sh" } });
    fireEvent.blur(input);

    await waitFor(() => expect(consoleError).toHaveBeenCalled());
    const callsAfterFailure = invokeMock.mock.calls.filter(
      (c) => c[0] === "set_command_hook",
    );
    expect(callsAfterFailure).toHaveLength(1);

    // Draft is unchanged, but the committed value must NOT have advanced past the failed write —
    // a second blur (e.g. the user tabbing away again) must retry, not no-op.
    fireEvent.blur(input);

    await waitFor(() =>
      expect(
        invokeMock.mock.calls.filter((c) => c[0] === "set_command_hook"),
      ).toHaveLength(2),
    );
    expect(invokeMock).toHaveBeenLastCalledWith("set_command_hook", {
      trigger: "post_convert",
      command: "/new.sh",
    });

    consoleError.mockRestore();
  });

  it("populates the correct command field from the file picker, not the other one", async () => {
    // Same copy-paste shape as the write tests above: two buttons, two triggers — a swapped
    // handler would still compile and still "work" for whichever field happens to be tested
    // alone, so both are asserted together against distinct picked paths.
    let pickedPath: string | null = "/picked/post-convert.sh";
    invokeMock.mockImplementation(((cmd: string) => {
      switch (cmd) {
        case "get_settings":
          return Promise.resolve(makeSettings());
        case "list_handbrake_presets":
          return Promise.resolve(["Fast 1080p30"]);
        case "get_preset_suffix":
          return Promise.resolve(".{resolution}-{codec}");
        case "generate_preset_suffix":
          return Promise.resolve(META);
        case "resolve_suffix_template":
          return Promise.resolve(".RESOLVED");
        case "get_command_hooks":
          return Promise.resolve({ postConvert: "", queueDrained: "" });
        case "pick_file":
          return Promise.resolve(pickedPath);
        case "update_setting":
        case "set_preset_suffix":
        case "set_command_hook":
          return Promise.resolve(undefined);
        case "get_platform_capabilities":
          return Promise.resolve({
            can_pause_process: true,
            priority_is_group_scoped: groupScopedFlag,
          });
        default:
          return Promise.reject(new Error(`unexpected invoke: ${cmd}`));
      }
    }) as typeof invoke);

    render(<SettingsPage />);
    const pcInput = await screen.findByLabelText(/command to run after each conversion/i);
    const qdInput = await screen.findByLabelText(/command to run when the queue finishes/i);
    await waitFor(() => expect(pcInput).toHaveValue(""));

    fireEvent.click(
      screen.getByLabelText("Choose a script to run after each conversion"),
    );
    await waitFor(() => expect(pcInput).toHaveValue("/picked/post-convert.sh"));
    expect(qdInput).toHaveValue(""); // the other field must not have moved

    // The value must be SAVED, not merely displayed. Persistence cannot ride on the input's
    // onBlur: clicking Browse focuses the button, so the input never blurs — the user sees the
    // path, quits from the Settings tab, and nothing was ever written. Asserting only on the
    // input's value cannot tell "picked and saved" from "picked and lost".
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("set_command_hook", {
        trigger: "post_convert",
        command: "/picked/post-convert.sh",
      }),
    );

    pickedPath = "/picked/queue-drained.sh";
    fireEvent.click(
      screen.getByLabelText("Choose a script to run when the queue finishes"),
    );
    await waitFor(() => expect(qdInput).toHaveValue("/picked/queue-drained.sh"));
    expect(pcInput).toHaveValue("/picked/post-convert.sh"); // unaffected by the second pick
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("set_command_hook", {
        trigger: "queue_drained",
        command: "/picked/queue-drained.sh",
      }),
    );
    // Exactly two writes, one per pick — and neither trigger got the other's path, which a
    // swapped save handler would produce while both inputs still displayed correctly.
    const writes = invokeMock.mock.calls.filter((c) => c[0] === "set_command_hook");
    expect(writes.map((c) => c[1])).toEqual([
      { trigger: "post_convert", command: "/picked/post-convert.sh" },
      { trigger: "queue_drained", command: "/picked/queue-drained.sh" },
    ]);
  });

  it("leaves the command field untouched when the file picker is cancelled", async () => {
    invokeMock.mockImplementation(((cmd: string) => {
      switch (cmd) {
        case "get_settings":
          return Promise.resolve(makeSettings());
        case "list_handbrake_presets":
          return Promise.resolve(["Fast 1080p30"]);
        case "get_preset_suffix":
          return Promise.resolve(".{resolution}-{codec}");
        case "generate_preset_suffix":
          return Promise.resolve(META);
        case "resolve_suffix_template":
          return Promise.resolve(".RESOLVED");
        case "get_command_hooks":
          return Promise.resolve({ postConvert: "/original.sh", queueDrained: "" });
        case "pick_file":
          return Promise.resolve(null); // cancelled dialog
        case "update_setting":
        case "set_preset_suffix":
        case "set_command_hook":
          return Promise.resolve(undefined);
        case "get_platform_capabilities":
          return Promise.resolve({
            can_pause_process: true,
            priority_is_group_scoped: groupScopedFlag,
          });
        default:
          return Promise.reject(new Error(`unexpected invoke: ${cmd}`));
      }
    }) as typeof invoke);

    render(<SettingsPage />);
    const input = await screen.findByLabelText(/command to run after each conversion/i);
    await waitFor(() => expect(input).toHaveValue("/original.sh"));

    fireEvent.click(
      screen.getByLabelText("Choose a script to run after each conversion"),
    );

    await waitFor(() =>
      expect(
        invokeMock.mock.calls.filter((c) => c[0] === "pick_file"),
      ).toHaveLength(1),
    );
    expect(input).toHaveValue("/original.sh");
    // Cancel is a no-op on BOTH halves: nothing displayed, and — now that a pick persists
    // immediately — nothing written either.
    expect(
      invokeMock.mock.calls.filter((c) => c[0] === "set_command_hook"),
    ).toHaveLength(0);
  });

  it("still lets the command fields be written after get_command_hooks fails, instead of disabling them forever", async () => {
    // A rejected read used to leave both hooks `null`: the field renders "" (indistinguishable
    // from "no hook configured") AND the `!== null` write guard blocks every save, with nothing
    // to retry it. Silent and permanent for the session.
    const consoleError = vi.spyOn(console, "error").mockImplementation(() => {});
    invokeMock.mockImplementation(((cmd: string) => {
      switch (cmd) {
        case "get_settings":
          return Promise.resolve(makeSettings());
        case "list_handbrake_presets":
          return Promise.resolve(["Fast 1080p30"]);
        case "get_preset_suffix":
          return Promise.resolve(".{resolution}-{codec}");
        case "generate_preset_suffix":
          return Promise.resolve(META);
        case "resolve_suffix_template":
          return Promise.resolve(".RESOLVED");
        case "get_command_hooks":
          return Promise.reject(new Error("boom"));
        case "update_setting":
        case "set_preset_suffix":
        case "set_command_hook":
          return Promise.resolve(undefined);
        case "get_platform_capabilities":
          return Promise.resolve({
            can_pause_process: true,
            priority_is_group_scoped: groupScopedFlag,
          });
        default:
          return Promise.reject(new Error(`unexpected invoke: ${cmd}`));
      }
    }) as typeof invoke);

    render(<SettingsPage />);
    const input = await screen.findByLabelText(/command to run after each conversion/i);
    // The MESSAGE, not merely "console.error ran": React logs its own warnings through
    // console.error, and a bare toHaveBeenCalled() resolved on one of those — before the
    // rejection had been handled at all — which made this test pass or fail on timing.
    await waitFor(() =>
      expect(consoleError).toHaveBeenCalledWith(
        "Couldn't read the command hooks:",
        expect.any(Error),
      ),
    );

    // Typed and blurred inside the retry: the catch's fallback re-syncs the draft one render
    // later, and an edit made before that lands is overwritten by it, so the blur would see no
    // diff and write nothing. Retrying is what makes this deterministic; once the fallback has
    // landed the write is issued synchronously, so exactly one write happens.
    await waitFor(() => {
      fireEvent.change(input, { target: { value: "/new.sh" } });
      fireEvent.blur(input);
      expect(invokeMock).toHaveBeenCalledWith("set_command_hook", {
        trigger: "post_convert",
        command: "/new.sh",
      });
    });
    expect(
      invokeMock.mock.calls.filter((c) => c[0] === "set_command_hook"),
    ).toHaveLength(1);
    consoleError.mockRestore();
  });

  it("labels the hook settings with the heading the README sends users to", async () => {
    // README: "Configure both under Settings -> Hooks". There was no such heading in the UI.
    renderWithSettings(makeSettings());
    expect(
      await screen.findByRole("heading", { name: "Hooks" }),
    ).toBeInTheDocument();
  });
});
