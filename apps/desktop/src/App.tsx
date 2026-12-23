import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { invoke, isTauri } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { open, save } from "@tauri-apps/plugin-dialog";
import {
  AlertTriangle,
  CheckCircle2,
  Disc3,
  FilePlus2,
  FolderOpen,
  FolderPlus,
  Info,
  Loader2,
  Trash2,
  X,
} from "lucide-react";

import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardHeader, CardTitle } from "@/components/ui/card";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Progress } from "@/components/ui/progress";
import { cn, formatBytes } from "@/lib/utils";

/* DTOs — mirror the serde structs in src-tauri/src/lib.rs (snake_case). */

interface PresetDto {
  id: string;
  label: string;
  sectors: number;
  bytes: number;
}

interface MediaOptionDto {
  id: string;
  label: string;
  family: string; // "CD" | "DVD"
  rewritable: boolean;
  default_preset_id: string;
  presets: PresetDto[];
}

interface EntryDto {
  source_path: string | null;
  disc_path: string;
  size_bytes: number;
  is_directory: boolean;
}

interface EstimateDto {
  total_sectors: number;
  total_bytes: number;
  file_bytes: number;
  overhead_sectors: number;
  capacity_sectors: number;
  capacity_bytes: number;
  fits: boolean;
  over_by_bytes: number;
}

interface IsoProgressDto {
  bytes_written: number;
  total_bytes: number;
  sectors_written: number;
  total_sectors: number;
  current_file: string | null;
  percent: number;
}

type Status = { kind: "info" | "success" | "error"; message: string } | null;

const CUSTOM_PRESET = "__custom__";
const MAX_VOLUME_LABEL = 32;

function errorMessage(err: unknown): string {
  if (typeof err === "string") return err;
  if (err instanceof Error) return err.message;
  return "Something went wrong. Please try again.";
}

const selectClassName =
  "flex h-9 w-full rounded-md border border-border bg-surface-inset px-3 py-1 text-sm text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-accent focus-visible:ring-offset-2 focus-visible:ring-offset-background disabled:cursor-not-allowed disabled:opacity-50";

export default function App() {
  const tauriAvailable = useMemo(() => {
    try {
      return isTauri();
    } catch {
      return false;
    }
  }, []);

  const [mediaOptions, setMediaOptions] = useState<MediaOptionDto[]>([]);
  const [mediaId, setMediaId] = useState<string>("");
  const [presetId, setPresetId] = useState<string>("");
  const [customSectors, setCustomSectors] = useState<string>("");
  const [volumeLabel, setVolumeLabel] = useState<string>("VIRTUALBURN");
  const [entries, setEntries] = useState<EntryDto[]>([]);
  const [estimate, setEstimate] = useState<EstimateDto | null>(null);
  const [estimateError, setEstimateError] = useState<string | null>(null);
  const [estimating, setEstimating] = useState(false);
  const [outputPath, setOutputPath] = useState<string>("");
  const [creating, setCreating] = useState(false);
  const [adding, setAdding] = useState(false);
  const creatingRef = useRef(false);
  const addingRef = useRef(false);
  const [progress, setProgress] = useState<IsoProgressDto | null>(null);
  const [status, setStatus] = useState<Status>(null);
  const [loadingMedia, setLoadingMedia] = useState(tauriAvailable);

  const selectedMedia = useMemo(
    () => mediaOptions.find((m) => m.id === mediaId) ?? null,
    [mediaOptions, mediaId],
  );
  const selectedPreset = useMemo(
    () => selectedMedia?.presets.find((p) => p.id === presetId) ?? null,
    [selectedMedia, presetId],
  );
  const isCustom = presetId === CUSTOM_PRESET;
  const parsedCustomSectors = useMemo(() => {
    if (!isCustom) return null;
    const n = Number(customSectors);
    return Number.isInteger(n) && n > 0 ? n : null;
  }, [isCustom, customSectors]);
  const customInvalid = isCustom && customSectors.trim() !== "" && parsedCustomSectors === null;

  const fileCount = useMemo(() => entries.filter((e) => !e.is_directory).length, [entries]);
  const dirCount = entries.length - fileCount;
  const entriesBytes = useMemo(
    () => entries.reduce((sum, e) => sum + e.size_bytes, 0),
    [entries],
  );

  const busy = creating || adding;
  const canCreate =
    tauriAvailable &&
    !busy &&
    entries.length > 0 &&
    volumeLabel.trim() !== "" &&
    outputPath.trim() !== "" &&
    estimate !== null &&
    estimate.fits &&
    !customInvalid &&
    (!isCustom || parsedCustomSectors !== null);

  /* Load media options from the backend — nothing about media is hardcoded here. */
  useEffect(() => {
    if (!tauriAvailable) return;
    let cancelled = false;
    (async () => {
      try {
        const options = await invoke<MediaOptionDto[]>("get_media_options");
        if (cancelled) return;
        setMediaOptions(options);
        const first = options[0];
        if (first) {
          setMediaId(first.id);
          setPresetId(first.default_preset_id);
        }
      } catch (err) {
        if (!cancelled) {
          setStatus({ kind: "error", message: `Could not load media options: ${errorMessage(err)}` });
        }
      } finally {
        if (!cancelled) setLoadingMedia(false);
      }
    })();
    return () => {
      cancelled = true;
    };
  }, [tauriAvailable]);

  const selectMedia = useCallback(
    (id: string) => {
      const media = mediaOptions.find((m) => m.id === id);
      if (!media) return;
      setMediaId(id);
      // Keep a custom sector count if the user typed one; otherwise use the
      // new medium's default preset (presets differ per family).
      if (presetId !== CUSTOM_PRESET) {
        setPresetId(media.default_preset_id);
      }
    },
    [mediaOptions, presetId],
  );

  /* Debounced real estimate from the ISO engine whenever inputs change. */
  const estimateSeq = useRef(0);
  useEffect(() => {
    if (!tauriAvailable || !mediaId || entries.length === 0) {
      setEstimate(null);
      setEstimateError(null);
      setEstimating(false);
      return;
    }
    if (isCustom && parsedCustomSectors === null) {
      setEstimate(null);
      setEstimateError(
        customSectors.trim() === ""
          ? "Enter a custom sector count to estimate capacity."
          : "Custom sectors must be a positive whole number.",
      );
      return;
    }
    const seq = ++estimateSeq.current;
    setEstimating(true);
    const timer = window.setTimeout(async () => {
      try {
        const result = await invoke<EstimateDto>("estimate_iso", {
          entries,
          mediaType: mediaId,
          presetId: isCustom ? null : presetId,
          customSectors: isCustom ? parsedCustomSectors : null,
          volumeLabel,
        });
        if (estimateSeq.current === seq) {
          setEstimate(result);
          setEstimateError(null);
        }
      } catch (err) {
        if (estimateSeq.current === seq) {
          setEstimate(null);
          setEstimateError(errorMessage(err));
        }
      } finally {
        if (estimateSeq.current === seq) setEstimating(false);
      }
    }, 300);
    return () => window.clearTimeout(timer);
  }, [
    tauriAvailable,
    entries,
    mediaId,
    presetId,
    isCustom,
    parsedCustomSectors,
    customSectors,
    volumeLabel,
  ]);

  const addPaths = useCallback(
    async (paths: string[]) => {
      if (paths.length === 0 || addingRef.current) return;
      addingRef.current = true;
      setAdding(true);
      try {
        const inspected = await invoke<EntryDto[]>("inspect_paths", { paths });
        const known = new Set(entries.map((e) => `${e.disc_path}\0${e.source_path ?? ""}`));
        const takenDiscPaths = new Map(entries.map((e) => [e.disc_path, e.source_path]));
        const next = [...entries];
        let skippedDuplicates = 0;
        let skippedCollisions = 0;
        for (const entry of inspected) {
          const key = `${entry.disc_path}\0${entry.source_path ?? ""}`;
          if (known.has(key)) {
            skippedDuplicates += 1;
            continue;
          }
          const existingSource = takenDiscPaths.get(entry.disc_path);
          if (existingSource !== undefined && existingSource !== entry.source_path) {
            skippedCollisions += 1;
            continue;
          }
          known.add(key);
          takenDiscPaths.set(entry.disc_path, entry.source_path);
          next.push(entry);
        }
        const notes: string[] = [];
        if (skippedDuplicates > 0) notes.push(`${skippedDuplicates} already added`);
        if (skippedCollisions > 0) {
          notes.push(`${skippedCollisions} skipped \u2014 another item already uses that disc path`);
        }
        setEntries(next);
        setStatus({
          kind: skippedCollisions > 0 ? "error" : "info",
          message:
            `Added ${next.length - entries.length} item${next.length - entries.length === 1 ? "" : "s"}` +
            (notes.length > 0 ? ` (${notes.join("; ")}).` : "."),
        });
      } catch (err) {
        setStatus({ kind: "error", message: errorMessage(err) });
      } finally {
        addingRef.current = false;
        setAdding(false);
      }
    },
    [entries],
  );

  const handleAddFiles = useCallback(async () => {
    try {
      const selected = await open({ multiple: true, directory: false, title: "Add files" });
      if (selected === null) return;
      await addPaths(Array.isArray(selected) ? selected : [selected]);
    } catch (err) {
      setStatus({ kind: "error", message: errorMessage(err) });
    }
  }, [addPaths]);

  const handleAddFolder = useCallback(async () => {
    try {
      const selected = await open({ multiple: true, directory: true, title: "Add folder" });
      if (selected === null) return;
      await addPaths(Array.isArray(selected) ? selected : [selected]);
    } catch (err) {
      setStatus({ kind: "error", message: errorMessage(err) });
    }
  }, [addPaths]);

  const removeEntry = useCallback((entry: EntryDto) => {
    setEntries((prev) =>
      prev.filter((e) => {
        if (e.disc_path === entry.disc_path && e.source_path === entry.source_path) return false;
        // Removing a folder removes everything under it on the disc.
        if (entry.is_directory && e.disc_path.startsWith(`${entry.disc_path}/`)) return false;
        return true;
      }),
    );
  }, []);

  const handleChooseOutput = useCallback(async () => {
    try {
      const base = volumeLabel.trim() || "virtualburn";
      const selected = await save({
        title: "Save ISO image",
        defaultPath: `${base}.iso`,
        filters: [{ name: "ISO disc image", extensions: ["iso"] }],
      });
      if (selected) setOutputPath(selected);
    } catch (err) {
      setStatus({ kind: "error", message: errorMessage(err) });
    }
  }, [volumeLabel]);

  const handleCreate = useCallback(async () => {
    if (!canCreate || creatingRef.current) return;
    creatingRef.current = true;
    setCreating(true);
    setProgress(null);
    setStatus({ kind: "info", message: "Creating ISO image…" });
    let unlisten: UnlistenFn | null = null;
    try {
      unlisten = await listen<IsoProgressDto>("iso-progress", (event) => {
        setProgress(event.payload);
      });
      const result = await invoke<EstimateDto>("create_iso", {
        entries,
        mediaType: mediaId,
        presetId: isCustom ? null : presetId,
        customSectors: isCustom ? parsedCustomSectors : null,
        volumeLabel,
        outputPath,
      });
      setEstimate(result);
      setProgress({
        bytes_written: result.total_bytes,
        total_bytes: result.total_bytes,
        sectors_written: result.total_sectors,
        total_sectors: result.total_sectors,
        current_file: null,
        percent: 100,
      });
      setStatus({
        kind: "success",
        message: `ISO created: ${outputPath} (${formatBytes(result.total_bytes)}, ${result.total_sectors.toLocaleString()} sectors).`,
      });
    } catch (err) {
      setStatus({ kind: "error", message: `Could not create ISO: ${errorMessage(err)}` });
    } finally {
      if (unlisten) unlisten();
      creatingRef.current = false;
      setCreating(false);
    }
  }, [
    canCreate,
    entries,
    mediaId,
    isCustom,
    presetId,
    parsedCustomSectors,
    volumeLabel,
    outputPath,
  ]);

  const capacityPercent =
    estimate && estimate.capacity_bytes > 0
      ? (estimate.total_bytes / estimate.capacity_bytes) * 100
      : 0;
  const overCapacity = estimate !== null && !estimate.fits;

  return (
    <div className="mx-auto flex min-h-screen w-full max-w-6xl flex-col gap-4 px-5 py-5">
      {/* Header */}
      <header className="flex items-center gap-3">
        <div className="flex h-11 w-11 items-center justify-center rounded-lg border border-border bg-surface shadow-hard-sm">
          <Disc3 className="h-6 w-6 text-accent" aria-hidden="true" />
        </div>
        <div>
          <h1 className="text-xl font-bold leading-tight tracking-tight">VirtualBurn</h1>
          <p className="text-sm text-muted-foreground">
            Phase 1: ISO image creator. Your virtual optical drive is coming.
          </p>
        </div>
        <Badge variant="secondary" className="ml-auto">
          Phase 1
        </Badge>
      </header>

      {/* Honest Phase 1 banner */}
      <div
        role="note"
        className="flex items-start gap-2.5 rounded-lg border border-accent/50 bg-accent/10 px-4 py-3 text-sm"
      >
        <Info className="mt-0.5 h-4 w-4 shrink-0 text-accent" aria-hidden="true" />
        <p>
          <strong className="font-semibold">Phase 1 creates disc images directly.</strong>{" "}
          The virtual drive and Windows driver arrive in Phase 4 — this build does not add a
          drive letter yet. Pick a medium, add files, and write a real ISO image.
        </p>
      </div>

      {!tauriAvailable && (
        <div
          role="alert"
          className="flex items-start gap-2.5 rounded-lg border border-danger/60 bg-danger-surface px-4 py-3 text-sm text-danger"
        >
          <AlertTriangle className="mt-0.5 h-4 w-4 shrink-0" aria-hidden="true" />
          <p>
            VirtualBurn&apos;s native backend isn&apos;t available in a plain browser. Run the
            desktop app (<code className="font-mono">npm run tauri dev</code>) to create ISO
            images.
          </p>
        </div>
      )}

      <main className="grid flex-1 grid-cols-1 gap-4 lg:grid-cols-[minmax(300px,380px)_1fr]">
        {/* Left column: media + label + output */}
        <div className="flex flex-col gap-4">
          <Card>
            <CardHeader>
              <CardTitle>1. Choose media</CardTitle>
            </CardHeader>
            <CardContent className="flex flex-col gap-3">
              {loadingMedia ? (
                <p className="flex items-center gap-2 text-sm text-muted-foreground">
                  <Loader2 className="h-4 w-4 animate-spin" aria-hidden="true" />
                  Loading media options…
                </p>
              ) : mediaOptions.length === 0 ? (
                <p className="text-sm text-muted-foreground">
                  {tauriAvailable
                    ? "No media options were returned by the backend."
                    : "Media options load from the desktop backend."}
                </p>
              ) : (
                <div
                  role="group"
                  aria-label="Media type"
                  className="grid grid-cols-2 gap-2 sm:grid-cols-3 lg:grid-cols-2"
                >
                  {mediaOptions.map((media) => {
                    const active = media.id === mediaId;
                    return (
                      <button
                        key={media.id}
                        type="button"
                        aria-pressed={active}
                        disabled={busy}
                        onClick={() => selectMedia(media.id)}
                        className={cn(
                          "flex flex-col items-start gap-1 rounded-md border px-3 py-2 text-left transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-accent focus-visible:ring-offset-2 focus-visible:ring-offset-background disabled:pointer-events-none disabled:opacity-50",
                          active
                            ? "border-accent bg-accent/10 shadow-hard-sm"
                            : "border-border bg-surface-inset hover:border-border-strong",
                        )}
                      >
                        <span className="text-sm font-semibold">{media.label}</span>
                        <span className="flex flex-wrap gap-1">
                          <Badge variant="secondary">{media.family}</Badge>
                          {media.rewritable && <Badge>Rewritable</Badge>}
                        </span>
                      </button>
                    );
                  })}
                </div>
              )}

              <div className="flex flex-col gap-1.5">
                <Label htmlFor="preset">Capacity</Label>
                <select
                  id="preset"
                  className={selectClassName}
                  value={presetId}
                  disabled={busy || !selectedMedia}
                  onChange={(e) => setPresetId(e.target.value)}
                >
                  {selectedMedia?.presets.map((preset) => (
                    <option key={preset.id} value={preset.id}>
                      {preset.label} — {formatBytes(preset.bytes)} (
                      {preset.sectors.toLocaleString()} sectors)
                    </option>
                  ))}
                  <option value={CUSTOM_PRESET}>Custom sector count…</option>
                </select>
              </div>

              {isCustom && (
                <div className="flex flex-col gap-1.5">
                  <Label htmlFor="custom-sectors">Custom sectors (2048 bytes each)</Label>
                  <Input
                    id="custom-sectors"
                    type="number"
                    inputMode="numeric"
                    min={1}
                    step={1}
                    placeholder="e.g. 360000"
                    value={customSectors}
                    disabled={busy}
                    aria-invalid={customInvalid}
                    aria-describedby="custom-sectors-hint"
                    onChange={(e) => setCustomSectors(e.target.value)}
                  />
                  <p id="custom-sectors-hint" className="text-xs text-faint-foreground">
                    {customInvalid
                      ? "Enter a positive whole number of sectors."
                      : parsedCustomSectors !== null
                        ? `= ${formatBytes(parsedCustomSectors * 2048)}`
                        : "For media sizes without a preset."}
                  </p>
                </div>
              )}

              <div className="flex flex-col gap-1.5">
                <Label htmlFor="volume-label">Volume label</Label>
                <Input
                  id="volume-label"
                  type="text"
                  maxLength={MAX_VOLUME_LABEL}
                  value={volumeLabel}
                  disabled={busy}
                  aria-describedby="volume-label-hint"
                  onChange={(e) => setVolumeLabel(e.target.value)}
                />
                <p id="volume-label-hint" className="text-xs text-faint-foreground">
                  Up to {MAX_VOLUME_LABEL} characters (Windows shows the first 16 as the disc
                  name when mounted).
                </p>
              </div>
            </CardContent>
          </Card>

          <Card>
            <CardHeader>
              <CardTitle>3. Save the ISO</CardTitle>
            </CardHeader>
            <CardContent className="flex flex-col gap-3">
              <div className="flex flex-col gap-1.5">
                <Label htmlFor="output-path">Output file</Label>
                <div className="flex gap-2">
                  <Input
                    id="output-path"
                    type="text"
                    readOnly
                    placeholder="No output file chosen"
                    value={outputPath}
                    className="font-mono text-xs"
                  />
                  <Button
                    variant="secondary"
                    disabled={busy || !tauriAvailable}
                    onClick={handleChooseOutput}
                  >
                    <FolderOpen aria-hidden="true" />
                    Browse…
                  </Button>
                </div>
              </div>

              <Button
                size="lg"
                className="w-full"
                disabled={!canCreate}
                onClick={handleCreate}
                aria-describedby="create-hint"
              >
                {creating ? (
                  <Loader2 className="animate-spin" aria-hidden="true" />
                ) : (
                  <Disc3 aria-hidden="true" />
                )}
                {creating ? "Creating ISO…" : "Create ISO"}
              </Button>
              <p id="create-hint" className="text-xs text-faint-foreground">
                {entries.length === 0
                  ? "Add at least one file or folder first."
                  : overCapacity
                    ? "Contents exceed the selected capacity."
                    : outputPath.trim() === ""
                      ? "Choose where to save the .iso file."
                      : "Writes a real ISO 9660 / Joliet image."}
              </p>

              {(creating || progress) && (
                <div className="flex flex-col gap-1.5">
                  <Progress
                    label="ISO creation progress"
                    value={progress?.percent ?? 0}
                    tone={progress && progress.percent >= 100 && !creating ? "success" : "accent"}
                  />
                  <p className="font-mono text-xs text-muted-foreground">
                    {progress
                      ? `${progress.percent.toFixed(1)}% · ${formatBytes(progress.bytes_written)} / ${formatBytes(progress.total_bytes)} · sector ${progress.sectors_written.toLocaleString()} / ${progress.total_sectors.toLocaleString()}${progress.current_file ? ` · ${progress.current_file}` : ""}`
                      : "Starting…"}
                  </p>
                </div>
              )}
            </CardContent>
          </Card>
        </div>

        {/* Right column: files + capacity */}
        <div className="flex min-h-0 flex-col gap-4">
          <Card className="flex min-h-0 flex-1 flex-col">
            <CardHeader className="flex-row items-center justify-between space-y-0">
              <CardTitle>2. Add files</CardTitle>
              <div className="flex gap-2">
                <Button
                  variant="secondary"
                  size="sm"
                  disabled={busy || !tauriAvailable}
                  onClick={handleAddFiles}
                >
                  <FilePlus2 aria-hidden="true" />
                  Add files
                </Button>
                <Button
                  variant="secondary"
                  size="sm"
                  disabled={busy || !tauriAvailable}
                  onClick={handleAddFolder}
                >
                  <FolderPlus aria-hidden="true" />
                  Add folder
                </Button>
                <Button
                  variant="ghost"
                  size="sm"
                  disabled={busy || entries.length === 0}
                  onClick={() => setEntries([])}
                >
                  <Trash2 aria-hidden="true" />
                  Clear all
                </Button>
              </div>
            </CardHeader>
            <CardContent className="flex min-h-0 flex-1 flex-col">
              {entries.length === 0 ? (
                <div className="flex flex-1 flex-col items-center justify-center gap-2 rounded-md border border-dashed border-border-strong bg-surface-inset px-6 py-10 text-center">
                  <Disc3 className="h-8 w-8 text-faint-foreground" aria-hidden="true" />
                  <p className="text-sm font-medium">No files yet</p>
                  <p className="max-w-sm text-xs text-muted-foreground">
                    Add files or a whole folder. Folders keep their structure on the disc,
                    including empty subfolders.
                  </p>
                </div>
              ) : (
                <>
                  <p className="pb-2 text-xs text-muted-foreground">
                    {fileCount.toLocaleString()} file{fileCount === 1 ? "" : "s"}
                    {dirCount > 0 &&
                      ` · ${dirCount.toLocaleString()} folder${dirCount === 1 ? "" : "s"}`}{" "}
                    · {formatBytes(entriesBytes)} of file data
                  </p>
                  <ul
                    aria-label="Files on the disc"
                    className="min-h-0 flex-1 divide-y divide-border overflow-y-auto rounded-md border border-border bg-surface-inset"
                  >
                    {entries.slice(0, 500).map((entry) => (
                      <li
                        key={`${entry.disc_path}\0${entry.source_path ?? ""}`}
                        className="flex items-center gap-3 px-3 py-1.5 text-sm"
                      >
                        <span
                          className={cn(
                            "min-w-0 flex-1 truncate font-mono text-xs",
                            entry.is_directory && "font-semibold text-accent",
                          )}
                          title={entry.source_path ?? entry.disc_path}
                        >
                          {entry.disc_path}
                          {entry.is_directory ? "/" : ""}
                        </span>
                        <span className="shrink-0 font-mono text-xs text-muted-foreground">
                          {entry.is_directory ? "folder" : formatBytes(entry.size_bytes)}
                        </span>
                        <Button
                          variant="ghost"
                          size="icon"
                          className="h-7 w-7 shrink-0"
                          disabled={busy}
                          aria-label={`Remove ${entry.disc_path}${entry.is_directory ? " and its contents" : ""}`}
                          onClick={() => removeEntry(entry)}
                        >
                          <X aria-hidden="true" />
                        </Button>
                      </li>
                    ))}
                  </ul>
                  {entries.length > 500 && (
                    <p className="pt-2 text-xs text-muted-foreground">
                      Showing the first 500 of {entries.length.toLocaleString()} items — all of
                      them are included in the image and the capacity estimate.
                    </p>
                  )}
                </>
              )}
            </CardContent>
          </Card>

          <Card>
            <CardHeader>
              <CardTitle>Capacity</CardTitle>
            </CardHeader>
            <CardContent className="flex flex-col gap-2">
              {estimateError ? (
                <p className="flex items-start gap-2 text-sm text-danger">
                  <AlertTriangle className="mt-0.5 h-4 w-4 shrink-0" aria-hidden="true" />
                  {estimateError}
                </p>
              ) : estimate ? (
                <>
                  <Progress
                    label="Disc capacity used"
                    value={capacityPercent}
                    tone={overCapacity ? "danger" : "accent"}
                  />
                  <div className="flex flex-wrap items-baseline justify-between gap-2 text-sm">
                    <span className={cn("font-mono text-xs", overCapacity && "text-danger")}>
                      {formatBytes(estimate.total_bytes)} / {formatBytes(estimate.capacity_bytes)}{" "}
                      ({capacityPercent.toFixed(1)}%)
                    </span>
                    {overCapacity ? (
                      <Badge variant="danger">
                        Over by {formatBytes(estimate.over_by_bytes)}
                      </Badge>
                    ) : (
                      <Badge variant="success">Fits</Badge>
                    )}
                  </div>
                  <p className="font-mono text-xs text-faint-foreground">
                    {estimate.total_sectors.toLocaleString()} /{" "}
                    {estimate.capacity_sectors.toLocaleString()} sectors · file data{" "}
                    {formatBytes(estimate.file_bytes)} · overhead{" "}
                    {estimate.overhead_sectors.toLocaleString()} sectors
                    {estimating ? " · updating…" : ""}
                  </p>
                </>
              ) : (
                <>
                  <Progress label="Disc capacity used" value={0} />
                  <p className="text-sm text-muted-foreground">
                    {entries.length === 0
                      ? selectedPreset
                        ? `${formatBytes(selectedPreset.bytes)} available on ${selectedMedia?.label ?? "the selected medium"}. Add files to see real usage.`
                        : "Add files to see real usage against the selected capacity."
                      : estimating
                        ? "Estimating…"
                        : "Capacity estimate will appear here."}
                  </p>
                </>
              )}
            </CardContent>
          </Card>
        </div>
      </main>

      {/* Status */}
      <div aria-live="polite" role="status" className="min-h-6">
        {status && (
          <p
            className={cn(
              "flex items-start gap-2 rounded-md border px-3 py-2 text-sm",
              status.kind === "success" && "border-success/60 bg-success-surface text-success",
              status.kind === "error" && "border-danger/60 bg-danger-surface text-danger",
              status.kind === "info" && "border-border bg-surface text-muted-foreground",
            )}
          >
            {status.kind === "success" ? (
              <CheckCircle2 className="mt-0.5 h-4 w-4 shrink-0" aria-hidden="true" />
            ) : status.kind === "error" ? (
              <AlertTriangle className="mt-0.5 h-4 w-4 shrink-0" aria-hidden="true" />
            ) : (
              <Info className="mt-0.5 h-4 w-4 shrink-0" aria-hidden="true" />
            )}
            <span className="break-all">{status.message}</span>
          </p>
        )}
      </div>
    </div>
  );
}
