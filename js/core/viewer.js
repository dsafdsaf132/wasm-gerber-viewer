import { MAX_FILE_SIZE_BYTES, NOTIFICATION_DURATION_MS } from "./config.js";
import {
  createLayerLoadProgress,
  markLayerLoadComplete,
  getLayerLoadModalFields,
} from "../loading/layer-load-progress.js";
import {
  MEMORY64_BROWSERS,
  WASM32_REASON_PINNED,
  WASM32_REASON_UNAVAILABLE,
  WASM32_REASON_UNSUPPORTED,
  WASM_VARIANT_32,
  WASM_VARIANT_64,
  exceedsWasm32Memory,
  getLinearMemoryLimitBytes,
  getPickingIndexReserveBytes,
  getRequestedWasmVariant,
  getWasmAddressBits,
  loadWasmPackage,
  resolveWasmVariantPlan,
  supportsMemory64,
} from "./wasm-variant.js";
import {
  clearLoadInProgress,
  describeLoadedFiles,
  isAppleMobileDevice,
  markLoadInProgress,
  takeInterruptedLoad,
} from "../loading/interrupted-load.js";
import { DiagnosticsLog } from "../ui/diagnostics.js";
import { getViewerElements } from "../ui/dom-elements.js";
import { DrawerController } from "../ui/drawer-controller.js";
import { enableDragScroll } from "../ui/drag-scroll.js";
import {
  formatFileSize,
  getErrorMessage,
  isNoGeometryError,
} from "../loading/file-utils.js";
import { LayerFilterStore } from "../layers/layer-filters.js";
import {
  clearLayerList as clearLayerListView,
  refreshLayerListInheritedAlpha,
  renderLayerList as renderLayerListView,
} from "../layers/layer-list.js";
import {
  drawMeasurementsOnContext,
  formatDimensionPair,
  formatMeasurementLength,
  renderMeasurements as renderMeasurementOverlay,
} from "../rendering/measurements.js";
import { formatGridSpacing, renderGridOverlay } from "../rendering/grid.js";
import { NotificationCenter } from "../ui/notifications.js";
import {
  collectLayerSources,
  fetchRemoteFile,
  getInitialOdbStepName,
  getInitialSourceRepeat,
  getInitialSourceRepeatOffset,
  getInitialSourceUrl,
  repeatLayerSources,
} from "../loading/source-loader.js";
import {
  collectDroppedEntries,
  getDroppedEntries,
} from "../loading/dropped-entries.js";
import { ScreenshotExporter } from "../rendering/screenshot-exporter.js";
import {
  calculateFitView as calculateViewportFit,
  canvasPointToWorld as canvasPointToWorldCoordinate,
  clampZoom as clampViewportZoom,
  getViewScaleX,
  getViewScaleY,
  getVisibleCanvasViewport,
  panCameraByScreenDelta,
  worldToCanvasPoint as worldToCanvasCoordinate,
  zoomCameraAtCanvasPoint,
} from "../rendering/viewport.js";
import { ViewerOptionsStore } from "../ui/viewer-options.js";
import { CompositeLayerDialog } from "../ui/composite-layer-dialog.js";
import { RenameLayerDialog } from "../ui/rename-layer-dialog.js";
import {
  COMPOSITE_LAYER_KIND,
  createCompositeLayerPresetBitset,
  createCompositePresetBitset,
  getCompositeAreaVisible,
  getCompositeBitsetByteLength,
  getCompositeSourceSlots,
  reconcileCompositeSources,
  setCompositeAreaVisible,
} from "../layers/composite-layers.js";

const WASM_INPUT_RESERVE_MARGIN_BYTES = 1024 * 1024;
const MAX_PARSE_WORKERS = 4;
const BYTES_PER_MIB = 1024 * 1024;
const RECYCLE_PARSE_WORKER_MEMORY_BYTES = 256 * BYTES_PER_MIB;
const RECYCLE_PARSE_WORKER_GROWTH_BYTES = 128 * BYTES_PER_MIB;
// Long enough to read the list of browsers; the notice can also be closed.
const MEMORY_LIMIT_NOTICE_DURATION_MS = 20_000;
// Share of a worker parse each stage it reports covers. Measured on a laptop:
// a 57 MiB layer of 3 million flashes spends about 87% of its parse running
// commands, 5% building render buffers and 7% copying the result out, while
// step-and-repeat layers of 6 and 24 million pads spend about 35-40%, 20%
// and 40-45%. The spans sit between the two, so the bar runs behind on the
// first kind and stands still for longer on the second: only the commands
// stage reports while it runs. Render buffers report between polarity
// layers, and the copy is one call.
const PARSE_STAGE_SPANS = {
  commands: [0, 0.6],
  geometry: [0.6, 0.75],
  packing: [0.75, 1],
};
// Share of loading one layer that is its parse. Adding the layer to the
// renderer took another 3% to 25% of the parse time on those layers. Building
// the picking index afterwards is counted on its own.
const LAYER_PARSE_SHARE = 0.9;
// Render data from which adding a layer takes long enough to show its stage.
const SLOW_LAYER_ADD_BYTES = 32 * BYTES_PER_MIB;
const ARC_TESSELLATION_QUALITY_LEVELS = {
  low: 0,
  normal: 1,
  high: 2,
};
const MINIMUM_FEATURE_PIXEL_VALUES = new Set([0, 1, 2]);
const DRILL_OUTLINE_PIXEL_VALUES = new Set([0, 1, 2, 3]);
const PTH_PLATING_MICROMETER_VALUES = new Set([10, 20, 30, 40, 50]);
const RENDERING_MODE_LAZY = "lazy";
const RENDERING_MODE_REALTIME = "realtime";
const RENDERING_MODE_VALUES = new Set([
  RENDERING_MODE_LAZY,
  RENDERING_MODE_REALTIME,
]);
const COMPOSITE_MODE_BLEND = "blend";
const COMPOSITE_MODE_STACK = "stack";
const COMPOSITE_MODE_VALUES = new Set([
  COMPOSITE_MODE_BLEND,
  COMPOSITE_MODE_STACK,
]);
const DEFAULT_BOARD_OUTLINE_BOUNDS_MARGIN_MM = 10;
const MM_PER_INCH = 25.4;
const BOARD_OUTLINE_BOUNDS_MARGIN_UNIT_MM = "mm";
const BOARD_OUTLINE_BOUNDS_MARGIN_UNIT_INCH = "inch";
const BOARD_OUTLINE_BOUNDS_MARGIN_UNIT_VALUES = new Set([
  BOARD_OUTLINE_BOUNDS_MARGIN_UNIT_MM,
  BOARD_OUTLINE_BOUNDS_MARGIN_UNIT_INCH,
]);
const INTERACTION_MODE_ON = "on";
const INTERACTION_MODE_OFF = "off";
const INTERACTION_MODE_VALUES = new Set([
  INTERACTION_MODE_ON,
  INTERACTION_MODE_OFF,
]);
const BOARD_OUTLINE_AUTO = "auto";
const BOARD_OUTLINE_BOUNDS = "bounds";
const LAZY_WHEEL_RENDER_DELAY_MS = 140;
const LAYER_TOUCH_DRAG_DELAY_MS = 500;
const LAYER_TOUCH_DRAG_CANCEL_PX = 8;
const LAYER_TOUCH_AUTOSCROLL_EDGE_PX = 56;
const LAYER_TOUCH_AUTOSCROLL_MAX_PX = 14;
const LAYER_REORDER_ANIMATION_MS = 180;
const LAYER_CONTEXT_MENU_MARGIN_PX = 8;
const DRILL_LAYER_KIND = "drill";
const GERBER_LAYER_KIND = "gerber";
const PTH_DRILL_TYPE = "pth";
const NPTH_DRILL_TYPE = "npth";
const DEFAULT_PTH_DRILL_COLOR = [1.0, 1.0, 0.0];
const DEFAULT_NPTH_DRILL_COLOR = [1.0, 1.0, 1.0];
const POINTER_TAP_MAX_MOVEMENT_VIEWPORT_RATIO = 0.006;
const TOUCH_TAP_MAX_MOVEMENT_VIEWPORT_RATIO = 0.024;
const FEATURE_PICK_MOUSE_VIEWPORT_RATIO = 0.008;
const FEATURE_PICK_TOUCH_VIEWPORT_RATIO = 0.032;
const FEATURE_CYCLE_MOUSE_VIEWPORT_RATIO = 0.006;
const FEATURE_CYCLE_TOUCH_VIEWPORT_RATIO = 0.025;

class ParseWorkerUnavailableError extends Error {
  constructor(message) {
    super(message);
    this.name = "ParseWorkerUnavailableError";
  }
}

function isParseWorkerUnavailableError(error) {
  return error instanceof ParseWorkerUnavailableError;
}

function hasRendererLayerId(value) {
  if (value === undefined || value === null) return false;
  const number = Number(value);
  return Number.isInteger(number) && number >= 0;
}

/** Total size of the typed arrays in a worker payload. */
function getTypedArrayBytes(value) {
  if (!value || typeof value !== "object") return 0;
  if (ArrayBuffer.isView(value)) return value.byteLength;
  let bytes = 0;
  for (const child of Object.values(value)) {
    bytes += getTypedArrayBytes(child);
  }
  return bytes;
}

function compositeBitsetsEqual(left, right) {
  if (left === right) return true;
  if (left?.byteLength !== right?.byteLength) return false;
  for (let index = 0; index < left.byteLength; index += 1) {
    if (left[index] !== right[index]) return false;
  }
  return true;
}

function mergeCompositeAreaCodes(current, discovered) {
  if (!(current instanceof Uint32Array) || current.length === 0) {
    return discovered;
  }
  if (!(discovered instanceof Uint32Array) || discovered.length === 0) {
    return current;
  }
  const merged = new Uint32Array(current.length + discovered.length);
  let currentIndex = 0;
  let discoveredIndex = 0;
  let outputIndex = 0;
  while (currentIndex < current.length || discoveredIndex < discovered.length) {
    const currentCode = currentIndex < current.length
      ? current[currentIndex]
      : Number.POSITIVE_INFINITY;
    const discoveredCode = discoveredIndex < discovered.length
      ? discovered[discoveredIndex]
      : Number.POSITIVE_INFINITY;
    const code = Math.min(currentCode, discoveredCode);
    merged[outputIndex] = code;
    outputIndex += 1;
    if (currentCode === code) currentIndex += 1;
    if (discoveredCode === code) discoveredIndex += 1;
  }
  if (outputIndex === current.length) {
    let unchanged = true;
    for (let index = 0; index < outputIndex; index += 1) {
      if (merged[index] !== current[index]) {
        unchanged = false;
        break;
      }
    }
    if (unchanged) return current;
  }
  if (outputIndex === merged.length) return merged;
  return merged.slice(0, outputIndex);
}

function compositeAreaPseudoColor(code) {
  const mask = 0xffffff;
  let value = (Number(code) + 1) & mask;
  value = (value ^ (value >>> 12)) & mask;
  value = Math.imul(value, 0x45d9f3) & mask;
  value = (value ^ (value >>> 11)) & mask;
  value = Math.imul(value, 0x119de1) & mask;
  value = (value ^ (value >>> 13)) & mask;
  return `rgb(${value & 0xff} ${(value >>> 8) & 0xff} ${(value >>> 16) & 0xff})`;
}

function isParseWorkerCapabilityErrorMessage(message) {
  const normalizedMessage = String(message ?? "").toLowerCase();
  return (
    normalizedMessage.includes("parse_gerber_layer") ||
    normalizedMessage.includes("parse worker api") ||
    normalizedMessage.includes("parse worker requires an updated wasm module") ||
    normalizedMessage.includes("failed to fetch dynamically imported module") ||
    normalizedMessage.includes("wasm_gerber_processor")
  );
}

function clampAlpha(alpha) {
  const value = Number(alpha);
  if (!Number.isFinite(value)) return 1;
  return Math.min(1, Math.max(0, value));
}

function normalizeOptionalLayerAlpha(alpha) {
  if (alpha === null || alpha === undefined) return null;
  const value = Number(alpha);
  if (!Number.isFinite(value)) return null;
  return clampAlpha(value);
}

function isDrillSource(source) {
  return source?.kind === DRILL_LAYER_KIND;
}

function isDrillLayer(layer) {
  return layer?.kind === DRILL_LAYER_KIND;
}

function isCompositeLayer(layer) {
  return layer?.kind === COMPOSITE_LAYER_KIND;
}

function isCompositeAreaSelection(selection) {
  return (
    selection?.featureType === "composite-area" &&
    isCompositeLayer(selection.layer)
  );
}

function isBoardOutlineLayer(layer) {
  if (!layer || isDrillLayer(layer) || isCompositeLayer(layer)) return false;
  return isBoardOutlineName(layer.name);
}

function isGerberLayer(layer) {
  return Boolean(layer && !isDrillLayer(layer) && !isCompositeLayer(layer));
}

function isBoardOutlineName(name) {
  const normalized = String(name ?? "").toLowerCase();
  const extensionMatch = normalized.match(/\.([a-z0-9]+)(?:\s*#\d+)?$/i);
  const extension = extensionMatch?.[1] ?? "";
  if (
    [
      "gko",
      "gml",
      "gm1",
      "gmb",
      "gbrd",
      "outline",
      "edge",
      "cuts",
    ].includes(extension)
  ) {
    return true;
  }
  if (normalized.includes("outline")) {
    return true;
  }

  return /(^|[^a-z0-9])(edge[-_. ]?cuts?|profile|contour|mechanical|mech|dimension)([^a-z0-9]|$)/i.test(
    normalized,
  );
}

function getLayerRenderBounds(layer) {
  return layer?.renderBounds ?? layer?.bounds ?? null;
}

function getLayerRawBounds(layer) {
  return layer?.bounds ?? null;
}

function getDefaultDrillColor(name) {
  return getDrillType(name) === NPTH_DRILL_TYPE
    ? [...DEFAULT_NPTH_DRILL_COLOR]
    : [...DEFAULT_PTH_DRILL_COLOR];
}

function getDrillType(name) {
  const normalized = String(name ?? "").toLowerCase();
  const isNpth = /(^|[^a-z0-9])(npth|non[-_ ]?plated|nonplated)([^a-z0-9]|$)/i.test(
    normalized,
  );
  return isNpth ? NPTH_DRILL_TYPE : PTH_DRILL_TYPE;
}

function expandBounds(bounds, amount) {
  const value = Number(amount);
  if (!bounds || !Number.isFinite(value) || value <= 0) {
    return bounds;
  }
  return {
    minX: bounds.minX - value,
    maxX: bounds.maxX + value,
    minY: bounds.minY - value,
    maxY: bounds.maxY + value,
  };
}

function normalizeBoardOutlineBoundsMarginMm(value) {
  if (
    value === null ||
    value === undefined ||
    (typeof value === "string" && value.trim() === "")
  ) {
    return DEFAULT_BOARD_OUTLINE_BOUNDS_MARGIN_MM;
  }
  const margin = Number(value);
  if (!Number.isFinite(margin)) {
    return DEFAULT_BOARD_OUTLINE_BOUNDS_MARGIN_MM;
  }
  return Math.max(0, margin);
}

function normalizeBoardOutlineBoundsMarginUnit(unit) {
  return BOARD_OUTLINE_BOUNDS_MARGIN_UNIT_VALUES.has(unit)
    ? unit
    : BOARD_OUTLINE_BOUNDS_MARGIN_UNIT_MM;
}

function formatBoardOutlineBoundsMarginInputValue(marginMm, unit) {
  const value =
    unit === BOARD_OUTLINE_BOUNDS_MARGIN_UNIT_INCH
      ? marginMm / MM_PER_INCH
      : marginMm;
  const decimals = unit === BOARD_OUTLINE_BOUNDS_MARGIN_UNIT_INCH ? 4 : 3;
  return String(Number(value.toFixed(decimals)));
}

function parseBoardOutlineBoundsMarginInputValue(value, unit) {
  if (
    value === null ||
    value === undefined ||
    (typeof value === "string" && value.trim() === "")
  ) {
    return DEFAULT_BOARD_OUTLINE_BOUNDS_MARGIN_MM;
  }
  const parsed = Number(value);
  if (!Number.isFinite(parsed)) {
    return DEFAULT_BOARD_OUTLINE_BOUNDS_MARGIN_MM;
  }
  const margin = Math.max(0, parsed);
  return unit === BOARD_OUTLINE_BOUNDS_MARGIN_UNIT_INCH
    ? margin * MM_PER_INCH
    : margin;
}

function normalizeDrillMetadata(metadata = {}) {
  const tools = Array.isArray(metadata.tools)
    ? metadata.tools
        .map((tool) => ({
          code: Number(tool.code),
          diameterMm: Number(tool.diameterMm),
          hitCount: Number(tool.hitCount ?? 0),
          slotCount: Number(tool.slotCount ?? 0),
        }))
        .filter(
          (tool) =>
            Number.isFinite(tool.code) &&
            Number.isFinite(tool.diameterMm) &&
            tool.diameterMm > 0,
        )
    : [];

  return {
    tools,
    hitCount: Number(metadata.hitCount ?? 0),
    slotCount: Number(metadata.slotCount ?? 0),
  };
}

function getWorkerErrorEventMessage(event) {
  const messages = [
    getErrorMessage(event?.error),
    event?.message,
  ].filter(
    (message) =>
      message &&
      message !== "undefined" &&
      message !== "null" &&
      message !== "Unknown error",
  );
  const message = messages[0] || "Gerber parse worker failed";
  const line = Number(event?.lineno);
  const column = Number(event?.colno);

  if (event?.filename && Number.isFinite(line) && line > 0) {
    const location = Number.isFinite(column) && column > 0
      ? `${event.filename}:${line}:${column}`
      : `${event.filename}:${line}`;
    return `${message} (${location})`;
  }

  return message;
}

function getUtf8ByteLength(value) {
  let bytes = 0;

  for (let i = 0; i < value.length; i++) {
    const code = value.charCodeAt(i);
    if (code < 0x80) {
      bytes += 1;
    } else if (code < 0x800) {
      bytes += 2;
    } else if (code >= 0xd800 && code <= 0xdbff && i + 1 < value.length) {
      const next = value.charCodeAt(i + 1);
      if (next >= 0xdc00 && next <= 0xdfff) {
        bytes += 4;
        i += 1;
      } else {
        bytes += 3;
      }
    } else {
      bytes += 3;
    }
  }

  return bytes;
}

function clampProgress(value) {
  if (!Number.isFinite(value)) return 0;
  return Math.min(1, Math.max(0, value));
}

/**
 * How much of a layer's parse a worker progress report stands for, from the
 * stage's span and how far the stage has got.
 */
function getParseProgressFraction({ stage, done, total } = {}) {
  const span = PARSE_STAGE_SPANS[stage];
  if (!span) return 0;
  const [start, end] = span;
  return start + (end - start) * clampProgress(done / total);
}

/**
 * Loading-modal stage while a layer parses, or parses again with memory64
 * after wasm32 ran out of memory.
 */
function getParseStageLabel(retry = false) {
  return retry ? "Parsing again with memory64" : "Parsing";
}

/**
 * Resolves once the browser has painted the page as it is now, so a status
 * shown just before a long synchronous WASM call stays on screen while the
 * call runs. Waiting for an animation frame alone is not enough: code that
 * continues from the frame callback runs before that frame is painted. A
 * hidden page gets no frames and only yields.
 */
function waitForPaint() {
  return new Promise((resolve) => {
    if (document.visibilityState === "hidden") {
      setTimeout(resolve, 0);
      return;
    }
    requestAnimationFrame(() => setTimeout(resolve, 0));
  });
}

function normalizeLayerOffset(offset = {}) {
  const x = Number(offset.x ?? 0);
  const y = Number(offset.y ?? 0);

  return {
    x: Number.isFinite(x) ? x : 0,
    y: Number.isFinite(y) ? y : 0,
  };
}

function hasLayerOffset(offset) {
  return offset.x !== 0 || offset.y !== 0;
}

function formatSelectedFeatureSummary(selection, { unit = "mm" } = {}) {
  if (!selection) return "";

  const { layer } = selection;
  const feature = selection.feature ?? selection;
  const parts = [];
  if (layer?.name) {
    parts.push(layer.name);
  }

  if (isDrillLayer(layer)) {
    parts.push(String(layer.drillType ?? PTH_DRILL_TYPE).toUpperCase());
  } else if (feature.aperture) {
    parts.push(feature.aperture);
  }

  parts.push(formatFeatureTypeLabel(feature, layer));

  if (
    !isDrillLayer(layer) &&
    feature.featureType !== "region" &&
    feature.apertureType
  ) {
    parts.push(formatApertureTypeLabel(feature));
  }

  parts.push(...formatFeaturePropertyParts(feature, unit));
  return parts.filter(Boolean).join(" | ");
}

function formatFeatureTypeLabel(feature, layer) {
  if (isDrillLayer(layer)) {
    return feature.aperture ?? "";
  }

  switch (feature.featureType) {
    case "aperture-flash":
      return "Aperture flash";
    case "aperture-draw":
      return "Aperture draw";
    case "arc-draw": {
      const arcCommand = feature.properties?.arcCommand;
      if (arcCommand === "G02" || arcCommand === "G03") {
        return `${arcCommand} arc draw`;
      }
      return "Arc draw";
    }
    case "region":
      return "Region";
    case "composite-area":
      return "Composite area";
    case "drill-hit":
      return "Drill hit";
    case "drill-slot":
      return "Drill slot";
    default:
      return "Feature";
  }
}

function formatApertureTypeLabel(feature) {
  if (feature.apertureType === "macro") {
    return feature.macroName
      ? `Macro aperture ${feature.macroName}`
      : "Macro aperture";
  }
  return `${feature.apertureType} aperture`;
}

function formatFeaturePropertyParts(feature, unit) {
  const properties = feature.properties ?? {};
  const parts = [];
  const diameter = Number(properties.diameter);
  const width = Number(properties.width);
  const height = Number(properties.height);
  const rotation = Number(properties.rotation);
  const vertices = Number(properties.vertices);
  const toolCode = Number(properties.toolCode);

  if (Number.isFinite(diameter) && diameter > 0) {
    parts.push(`dia ${formatMeasurementLength(diameter, unit)}`);
  } else if (
    Number.isFinite(width) &&
    Number.isFinite(height) &&
    width > 0 &&
    height > 0
  ) {
    parts.push(`size ${formatDimensionPair(width, height, unit)}`);
  }

  if (Number.isFinite(rotation) && rotation !== 0) {
    parts.push(`rot ${((-rotation * 180) / Math.PI).toFixed(2)} deg`);
  }
  if (Number.isFinite(vertices) && vertices > 0) {
    parts.push(`${Math.trunc(vertices)} vertices`);
  }
  const formattedToolCode = Number.isFinite(toolCode) && toolCode > 0
    ? `T${String(Math.trunc(toolCode)).padStart(2, "0")}`
    : "";
  if (formattedToolCode && formattedToolCode !== feature.aperture) {
    parts.push(formattedToolCode);
  }

  return parts;
}

function getParseWorkerCount(layerCount) {
  if (layerCount <= 1 || typeof Worker === "undefined") {
    return 0;
  }

  const hardwareConcurrency = Number(globalThis.navigator?.hardwareConcurrency);
  const availableWorkers = Number.isFinite(hardwareConcurrency)
    ? Math.max(1, hardwareConcurrency - 1)
    : 2;

  return Math.min(layerCount, availableWorkers, MAX_PARSE_WORKERS);
}

class GerberParseWorkerPool {
  constructor(
    workerCount,
    { wasmVariant = WASM_VARIANT_32, fallbackWasmVariant = null } = {},
  ) {
    this.targetWorkerCount = workerCount;
    this.workers = [];
    this.idleWorkers = [];
    this.queue = [];
    this.activeTasks = new Map();
    this.nextTaskId = 0;
    this.isDisposed = false;
    this.unavailableError = null;
    this.wasmVariant = wasmVariant;
    // Build that parses a layer again after `wasmVariant` ran out of memory on
    // it. Those layers are the largest ones, so they are parsed one at a time
    // in a worker of their own that is terminated afterwards.
    this.fallbackWasmVariant = fallbackWasmVariant;
    this.fallbackQueue = [];
    this.fallbackWorker = null;
    this.fallbackTask = null;
    this.workerUrl = new URL("../loading/gerber-parse-worker.js", import.meta.url);

    try {
      for (let index = 0; index < workerCount; index++) {
        this.addIdleWorker();
      }
    } catch (error) {
      for (const worker of this.workers) {
        worker.terminate();
      }
      this.workers = [];
      this.idleWorkers = [];
      throw error;
    }
  }

  get size() {
    return this.workers.length || this.targetWorkerCount;
  }

  createWorker() {
    const worker = new Worker(this.workerUrl, { type: "module" });
    worker.addEventListener("message", (event) =>
      this.handleWorkerMessage(worker, event),
    );
    worker.addEventListener("error", (event) =>
      this.handleWorkerError(worker, event),
    );
    return worker;
  }

  addIdleWorker() {
    const worker = this.createWorker();
    this.workers.push(worker);
    this.idleWorkers.push(worker);
    return worker;
  }

  rejectRemainingTasksAsUnavailable(error) {
    const unavailableError =
      error instanceof ParseWorkerUnavailableError
        ? error
        : new ParseWorkerUnavailableError(getErrorMessage(error));
    this.unavailableError = unavailableError;

    for (const queuedTask of this.queue) {
      queuedTask.reject(unavailableError);
    }
    this.queue = [];

    for (const activeTask of this.activeTasks.values()) {
      activeTask.reject(unavailableError);
    }
    this.activeTasks.clear();
    this.rejectFallbackTasks(unavailableError);

    for (const worker of this.workers) {
      worker.terminate();
    }
    this.workers = [];
    this.idleWorkers = [];
  }

  createTaskMessage(task, wasmVariant) {
    return {
      id: task.id,
      content: task.content,
      offset: task.offset,
      kind: task.options.kind,
      preserveArcRegions: task.options.preserveArcRegions,
      arcTessellationQuality: task.options.arcTessellationQuality,
      interactionsEnabled: task.options.interactionsEnabled,
      wasmVariant,
    };
  }

  rejectFallbackTasks(error) {
    for (const task of this.fallbackQueue) {
      task.reject(error);
    }
    this.fallbackQueue = [];
    this.fallbackTask?.reject(error);
    this.fallbackTask = null;
    this.fallbackWorker?.terminate();
    this.fallbackWorker = null;
  }

  retryWithFallback(
    task,
    errorMessage,
    { retryVariant = this.fallbackWasmVariant, serialWait = false } = {},
  ) {
    task.fallbackReason = errorMessage;
    task.retryVariant = retryVariant;
    task.serialWait = serialWait;
    // The parse starts over; until the retry reports, it has done nothing.
    this.reportTaskProgress(task, { stage: "commands", done: 0, total: 1 }, true);
    this.fallbackQueue.push(task);
    this.pumpFallback();
  }

  /**
   * Passes a worker's `{ stage, done, total }` report to the task's
   * `onProgress`, with `retry` set while the fallback build parses it again.
   */
  reportTaskProgress(task, progress, retry = false) {
    try {
      task.onProgress?.({ ...progress, retry });
    } catch (error) {
      console.warn("[Parse] Progress callback failed:", error);
    }
  }

  terminatePoolWorkers() {
    for (const worker of this.workers) {
      worker.terminate();
    }
    this.workers = [];
    this.idleWorkers = [];
  }

  pumpFallback() {
    if (this.fallbackWorker || this.fallbackQueue.length === 0) {
      return;
    }

    const nextTask = this.fallbackQueue[0];
    if (nextTask.serialWait) {
      if (this.activeTasks.size > 0 || this.queue.length > 0) {
        return;
      }
      // Free parallel workers before retrying on a single isolated worker so
      // peak memory is limited to one worker instance.
      this.terminatePoolWorkers();
    }

    const task = this.fallbackQueue.shift();
    const retryVariant = task.retryVariant ?? this.fallbackWasmVariant;
    const finish = (settle) => {
      if (this.fallbackTask !== task) return;
      this.fallbackTask = null;
      this.fallbackWorker?.terminate();
      this.fallbackWorker = null;
      settle();
      this.pumpFallback();
    };
    const fail = (message) =>
      finish(() =>
        task.reject(
          new Error(
            `${message} (${retryVariant} retry after ${this.wasmVariant} failed: ${task.fallbackReason})`,
          ),
        ),
      );

    try {
      const worker = new Worker(this.workerUrl, { type: "module" });
      this.fallbackWorker = worker;
      this.fallbackTask = task;
      worker.addEventListener("message", (event) => {
        if (event.data?.id !== task.id) return;
        if (event.data.progress) {
          if (this.fallbackTask === task) {
            this.reportTaskProgress(task, event.data.progress, true);
          }
          return;
        }
        if (event.data.ok) {
          finish(() =>
            task.resolve({
              renderPayload: event.data.parsedLayer,
              interactionPayload: event.data.interactionPayload ?? null,
              odbDiagnostics: event.data.odbDiagnostics ?? null,
              wasmVariant: retryVariant,
              singleWorkerRetry: Boolean(task.serialWait),
              fallbackReason: task.fallbackReason,
            }),
          );
        } else {
          fail(event.data.error || "Failed to parse Gerber layer");
        }
      });
      worker.addEventListener("error", (event) => {
        event?.preventDefault?.();
        fail(getWorkerErrorEventMessage(event));
      });
      worker.postMessage(this.createTaskMessage(task, retryVariant));
    } catch (error) {
      this.fallbackTask = task;
      fail(getErrorMessage(error));
    }
  }

  /**
   * Parses one layer in a worker. `onProgress({ stage, done, total, retry })`
   * hears how far the parse has got; see parse_gerber_layer_payload_with_progress.
   */
  parse(content, offset, options = {}, onProgress = null) {
    if (this.isDisposed) {
      return Promise.reject(new Error("Parse worker pool has been disposed"));
    }
    if (this.unavailableError) {
      return Promise.reject(this.unavailableError);
    }
    if (this.idleWorkers.length === 0 && this.workers.length < this.targetWorkerCount) {
      try {
        this.addIdleWorker();
      } catch (error) {
        if (this.workers.length === 0) {
          return Promise.reject(new ParseWorkerUnavailableError(getErrorMessage(error)));
        }
      }
    }

    const id = this.nextTaskId++;
    return new Promise((resolve, reject) => {
      this.queue.push({
        id,
        content,
        offset,
        options,
        onProgress,
        resolve,
        reject,
      });
      this.pump();
    });
  }

  pump() {
    while (this.idleWorkers.length > 0 && this.queue.length > 0) {
      const worker = this.idleWorkers.pop();
      const task = this.queue.shift();
      this.activeTasks.set(worker, task);
      try {
        worker.postMessage(this.createTaskMessage(task, this.wasmVariant));
      } catch (error) {
        this.activeTasks.delete(worker);
        const unavailableError = new ParseWorkerUnavailableError(
          `Failed to send parse task to worker: ${getErrorMessage(error)}`,
        );
        task.reject(unavailableError);
        this.rejectRemainingTasksAsUnavailable(unavailableError);
        return;
      }
    }
  }

  handleWorkerMessage(worker, event) {
    const task = this.activeTasks.get(worker);
    if (!task || event.data?.id !== task.id) {
      return;
    }
    if (event.data.progress) {
      this.reportTaskProgress(task, event.data.progress);
      return;
    }

    this.activeTasks.delete(worker);
    let shouldRecycle = this.shouldRecycleWorker(event.data?.workerMemory);

    if (event.data.ok) {
      task.resolve({
        renderPayload: event.data.parsedLayer,
        interactionPayload: event.data.interactionPayload ?? null,
        odbDiagnostics: event.data.odbDiagnostics ?? null,
        wasmVariant: this.wasmVariant,
      });
    } else {
      const errorMessage = event.data.error || "Failed to parse Gerber layer";
      if (
        event.data.workerUnavailable ||
        isParseWorkerCapabilityErrorMessage(errorMessage)
      ) {
        const error = new ParseWorkerUnavailableError(errorMessage);
        task.reject(error);
        this.rejectRemainingTasksAsUnavailable(error);
        return;
      }

      // A parse that did not return normally may have left the instance with
      // half-updated state and memory nothing will free; the next layer must
      // not inherit it, whether or not this one is retried.
      if (!event.data.instanceIntact) {
        shouldRecycle = true;
      }
      if (this.fallbackWasmVariant && event.data.memoryExhausted) {
        // The instance that ran out of memory may have trapped mid-parse.
        shouldRecycle = true;
        this.retryWithFallback(task, errorMessage, {
          retryVariant: this.fallbackWasmVariant,
          serialWait: false,
        });
      } else if (
        !this.fallbackWasmVariant &&
        event.data.memoryExhausted &&
        this.targetWorkerCount > 1 &&
        !task.retriedSingleWorker
      ) {
        shouldRecycle = true;
        task.retriedSingleWorker = true;
        this.retryWithFallback(task, errorMessage, {
          retryVariant: this.wasmVariant,
          serialWait: true,
        });
      } else {
        const error = new Error(errorMessage);
        error.wasmFailure = {
          trapped: Boolean(event.data.trapped),
          memoryBytes: Number(event.data.workerMemory?.afterBytes) || 0,
        };
        task.reject(error);
      }
    }

    if (!this.isDisposed) {
      if (shouldRecycle) {
        this.recycleWorker(worker);
      } else {
        this.idleWorkers.push(worker);
      }
    }

    this.pump();
    if (this.activeTasks.size === 0 && this.queue.length === 0) {
      this.pumpFallback();
    }
  }

  shouldRecycleWorker(memory) {
    const beforeBytes = Number(memory?.beforeBytes);
    const afterBytes = Number(memory?.afterBytes);
    if (!Number.isFinite(afterBytes)) {
      return false;
    }

    const growthBytes = Number.isFinite(beforeBytes)
      ? Math.max(0, afterBytes - beforeBytes)
      : 0;
    return (
      afterBytes >= RECYCLE_PARSE_WORKER_MEMORY_BYTES ||
      growthBytes >= RECYCLE_PARSE_WORKER_GROWTH_BYTES
    );
  }

  recycleWorker(worker) {
    worker.terminate();
    this.workers = this.workers.filter((item) => item !== worker);

    if (this.isDisposed || this.queue.length === 0) {
      return;
    }

    try {
      this.addIdleWorker();
    } catch (error) {
      if (this.workers.length === 0) {
        this.unavailableError = new ParseWorkerUnavailableError(
          `Failed to recreate parse worker: ${getErrorMessage(error)}`,
        );
        for (const queuedTask of this.queue) {
          queuedTask.reject(this.unavailableError);
        }
        this.queue = [];
      }
    }
  }

  handleWorkerError(worker, event) {
    event?.preventDefault?.();
    const error = new ParseWorkerUnavailableError(
      getWorkerErrorEventMessage(event),
    );
    this.rejectRemainingTasksAsUnavailable(error);
  }

  dispose() {
    this.isDisposed = true;
    for (const task of this.queue) {
      task.reject(new Error("Parse worker pool has been disposed"));
    }
    for (const task of this.activeTasks.values()) {
      task.reject(new Error("Parse worker pool has been disposed"));
    }
    this.queue = [];
    this.activeTasks.clear();
    this.rejectFallbackTasks(new Error("Parse worker pool has been disposed"));

    for (const worker of this.workers) {
      worker.terminate();
    }
    this.workers = [];
    this.idleWorkers = [];
  }
}

function isFatalWasmRuntimeError(error) {
  const message = getErrorMessage(error);
  return (
    (typeof WebAssembly !== "undefined" &&
      error instanceof WebAssembly.RuntimeError) ||
    message.includes("recursive use of an object detected")
  );
}

export class GerberViewer {
  constructor() {
    Object.assign(this, getViewerElements());
    this.gl = null; // WebGL2 context

    // WASM module and single processor
    this.wasmModule = null;
    this.wasmExports = null;
    this.wasmVariantPlan = resolveWasmVariantPlan({ requested: WASM_VARIANT_32 });
    this.wasmAddressBits = 32;
    // Why the main instance runs wasm32 (WASM32_REASON_*), or null on memory64.
    this.wasm32Reason = null;
    this.wasmProcessor = null;
    this.interactionProcessor = null;
    this.interactionsEnabled = true;
    this.featurePickingAvailable = true;
    this.isWebGlContextLost = false;
    this.isRestoringWebGlContext = false;
    this.webGlContextGeneration = 0;
    this.webGlRestorePromise = null;
    this.activeWebGlRestoreState = null;
    this.isRecoveringWasmProcessor = false;
    this.wasmRecoveryPromise = null;
    this.activeWasmRecoveryState = null;
    this.pendingFatalWasmRecovery = false;
    this.isInitialUrlLoading = Boolean(getInitialSourceUrl());
    this.isLoadingLayers = false;
    this.loadingWorkspaceStatus = "Loading files";
    this.loadingModalFocusReturn = null;
    this.pendingRenderFrame = null;

    // Layers
    this.layers = [];
    this.nextLayerDomId = 0;
    this.draggedLayerId = null;
    this.layerDropIndex = null;
    this.layerTouchDrag = null;
    this.layerTouchDragTimer = null;
    this.layerTouchScrollFrame = null;
    this.layerTouchScrollVelocity = 0;
    this.layerTouchSuppressClickUntil = 0;
    this.layerContextMenuButtons = new Map();
    this.layerContextMenu = this.createLayerContextMenu();
    this.layerContextMenuLayerId = null;
    this.layerContextMenuRestoreLayerId = null;
    this.layerContextMenuTrigger = null;
    this.pendingViewerFocusRestore = null;
    this.pendingLayerRecordsForRecovery = null;
    this.wasmMemoryExhausted = false;
    this.pendingLazyRenderTimer = null;
    this.lazyViewportRenderState = null;
    this.isViewportTransformActive = false;
    this.boardOutlineSelection = BOARD_OUTLINE_AUTO;
    this.compositeSelection = null;
    this.compositeSelectionPresets = null;
    this.nextCompositeNumber = 1;
    this.compositeLayerListRefreshPending = false;

    // Camera
    this.camera = {
      zoom: 1.0,
      offsetX: 0.0,
      offsetY: 0.0,
      flipX: false,
      flipY: false,
    };
    this.fitViewZoom = null;
    this.minZoom = 0.000001;
    this.maxZoom = 1000000.0;

    // Interaction
    this.isPanning = false;
    this.pointerGestureDidPan = false;
    this.rendererInteractionGeneration = 0;
    this.mouseGestureRendererGeneration = null;
    this.lastMousePos = { x: 0, y: 0 };
    this.mouseDownPos = { x: 0, y: 0 };
    this.selectedFeature = null;
    this.lastFeaturePick = null;

    // Touch interaction
    this.isTouching = false;
    this.touches = [];
    this.initialPinchDistance = null;
    this.lastPinchDistance = null;
    this.lastTouchCenter = { x: 0, y: 0 };
    this.touchStartPoint = null;
    this.touchTapPoint = null;
    this.touchTapIdentifier = null;
    this.touchTapCandidate = false;
    this.touchGestureWasMultitouch = false;
    this.touchGestureRendererGeneration = null;
    this.activeRulerTouchIdentifier = null;
    this.rulerTouchStartPoint = null;
    this.rulerTouchPoint = null;

    // Colors
    this.colorPalette = [
      [0.0, 1.0, 0.0], // Green
      [0.0, 0.0, 1.0], // Blue
      [1.0, 1.0, 0.0], // Yellow
      [1.0, 0.0, 1.0], // Magenta
      [0.0, 1.0, 1.0], // Cyan
      [1.0, 0.0, 0.0], // Red
    ];
    this.nextColorIndex = 0;

    // Global alpha
    this.globalAlpha = 0.7;
    this.diagnostics = new DiagnosticsLog({ container: this.diagnosticList });
    this.activePanel = "layers";
    this.isCanvasLight = false;
    this.isRulerActive = false;
    this.rulerStartPoint = null;
    this.rulerHoverPoint = null;
    this.measurements = [];
    this.measurementUnit = "mm";
    this.layerFilterStore = new LayerFilterStore();
    this.viewerOptionsStore = new ViewerOptionsStore();
    this.preserveArcRegions = Boolean(
      this.viewerOptionsStore.get("preserveArcRegions"),
    );
    this.arcTessellationQuality =
      this.viewerOptionsStore.get("arcTessellationQuality") ?? "normal";
    this.minimumFeaturePixels = Number(
      this.viewerOptionsStore.get("minimumFeaturePixels") ?? 1,
    );
    this.antiAliasing = this.viewerOptionsStore.get("antiAliasing") === true;
    this.msaaSamples = this.viewerOptionsStore.get("msaaSamples") ?? 4;
    this.grid = this.viewerOptionsStore.get("grid") === true;
    // The view the grid was last drawn for. Compared field by field so that
    // checking for a redraw allocates nothing.
    this.gridRenderState = {
      drawn: false,
      rectWidth: 0,
      rectHeight: 0,
      canvasWidth: 0,
      canvasHeight: 0,
      zoom: 0,
      offsetX: 0,
      offsetY: 0,
      flipX: false,
      flipY: false,
      unit: "",
    };
    this.boardOutlineBoundsMarginMm = normalizeBoardOutlineBoundsMarginMm(
      this.viewerOptionsStore.get("boardOutlineBoundsMarginMm"),
    );
    this.boardOutlineBoundsMarginUnit = normalizeBoardOutlineBoundsMarginUnit(
      this.viewerOptionsStore.get("boardOutlineBoundsMarginUnit"),
    );
    this.drillOutlinePixels = Number(
      this.viewerOptionsStore.get("drillOutlinePixels") ?? 0,
    );
    this.pthPlatingMicrometers = Number(
      this.viewerOptionsStore.get("pthPlatingMicrometers") ?? 20,
    );
    const storedRenderingMode = this.viewerOptionsStore.get("renderingMode");
    this.renderingMode = RENDERING_MODE_VALUES.has(storedRenderingMode)
      ? storedRenderingMode
      : RENDERING_MODE_LAZY;
    const storedCompositeMode = this.viewerOptionsStore.get("compositeMode");
    this.compositeMode = COMPOSITE_MODE_VALUES.has(storedCompositeMode)
      ? storedCompositeMode
      : COMPOSITE_MODE_BLEND;
    this.interactionsOptionEnabled =
      this.viewerOptionsStore.get("interactionsEnabled") !== false;
    this.interactionsEnabled = this.interactionsOptionEnabled;
    this.featurePickingAvailable = this.interactionsEnabled;
    this.drawerController = new DrawerController({
      drawer: this.drawer,
      resizeHandle: this.resizeHandle,
      toggleButton: this.drawerToggleBtn,
      dropZone: this.dropZone,
      refreshIcons: () => this.refreshIcons(),
      captureViewState: () => this.captureCanvasViewState(),
      onResizeEnd: (viewState) => {
        this.resizeCanvas({ preserveViewState: viewState });
      },
    });
    this.notifications = new NotificationCenter({
      notification: this.notification,
      titleElement: this.notificationTitle,
      messageElement: this.notificationMessage,
      durationMs: NOTIFICATION_DURATION_MS,
      onNotify: (level, title, detail) => this.addDiagnostic(level, title, detail),
    });
    this.compositeLayerDialog = new CompositeLayerDialog({
      getGerberLayers: () => this.layers.filter(isGerberLayer),
      refreshIcons: () => this.refreshIcons(),
    });
    this.renameLayerDialog = new RenameLayerDialog({
      refreshIcons: () => this.refreshIcons(),
    });
    this.screenshotExporter = new ScreenshotExporter({
      canvas: this.canvas,
      screenshotButton: this.screenshotBtn,
      dialog: this.screenshotDialog,
      form: this.screenshotForm,
      backgroundToggle: this.screenshotBackgroundToggle,
      scaleSelect: this.screenshotScaleSelect,
      resolution: this.screenshotResolution,
      progressLabel: this.screenshotProgressLabel,
      progressValue: this.screenshotProgressValue,
      progressBar: this.screenshotProgressBar,
      cancelButton: this.screenshotCancelBtn,
      dismissButton: this.screenshotDismissBtn,
      exportButton: this.screenshotExportBtn,
      getGl: () => this.gl,
      getWasmModule: () => this.wasmModule,
      getWasmProcessor: () => this.wasmProcessor,
      getLayers: () => this.layers,
      getParseOptions: () => this.getParseOptions(),
      getRenderOptions: () => this.getRenderOptions(),
      getRenderState: (rect) => ({
        viewScaleX: this.getViewScaleX(),
        viewScaleY: this.getViewScaleY(),
        offsetX: this.camera.offsetX,
        offsetY: this.camera.offsetY,
        canvasWidth: this.canvas.width,
        canvasHeight: this.canvas.height,
        rectWidth: rect.width,
        rectHeight: rect.height,
        globalAlpha: this.getCompositeAlpha(),
        compositeMode: this.compositeMode,
        backgroundColor: this.isCanvasLight ? "#f8fafc" : "#020617",
        measurements: this.measurements.map((measurement) => ({
          start: { ...measurement.start },
          end: { ...measurement.end },
        })),
        rulerStartPoint: this.rulerStartPoint ? { ...this.rulerStartPoint } : null,
        rulerHoverPoint: this.rulerHoverPoint ? { ...this.rulerHoverPoint } : null,
        measurementUnit: this.measurementUnit,
      }),
      isWebGlUnavailable: () => this.isRendererBusy(),
      drawMeasurements: (context, renderState) =>
        this.drawMeasurementsOnContext(context, renderState),
      showError: (message) => this.showError(message),
      onCompositeError: ({ name, error }) =>
        this.addDiagnostic(
          "warning",
          `Screenshot skipped composite: ${name}`,
          error,
        ),
      getBoardOutlineSelection: () => this.boardOutlineSelection,
    });
  }

  async init() {
    // A load still marked as running means the browser ended this page
    // during it, typically for running out of memory.
    const interruptedLoad = takeInterruptedLoad();
    // Leaving the page on purpose is not a crash.
    window.addEventListener("pagehide", () => clearLoadInProgress());

    // Load WASM module
    await this.loadMainWasmPackage();

    this.createWebGlProcessor();
    this.normalizePersistedParserOptions();

    // Resize Canvas
    this.resizeCanvas();
    const handleViewportResize = () => {
      this.resizeCanvas();
      this.drawerController.updateToggleState();
      if (this.screenshotDialog.open) {
        this.updateScreenshotResolutionPreview();
      }
    };
    window.addEventListener("resize", handleViewportResize);
    window.visualViewport?.addEventListener("resize", handleViewportResize);

    this.setupEventListeners();

    // Initial render
    this.updateEmptyStateHint();
    this.renderLayerList();
    this.refreshIcons();
    this.syncOptionControls();
    this.syncFilterInputs();
    this.updateUiState();
    this.updateRulerControls();
    this.updateMeasurementUnitControl();
    this.updateViewFlipControls();
    this.requestRender();
    // Loading the same ?url= again would end the page the same way, so it
    // waits for the user to reload.
    const reloadingInterruptedUrl =
      Boolean(interruptedLoad?.sourceUrl) &&
      interruptedLoad.sourceUrl === getInitialSourceUrl();
    if (interruptedLoad) {
      this.showInterruptedLoadNotice(interruptedLoad, {
        skippedUrl: reloadingInterruptedUrl,
      });
    }
    this.loadInitialUrlSource({ skip: reloadingInterruptedUrl });
  }

  /**
   * Loads the main instance's package: the memory64 build where the browser
   * supports it (and `?wasm=32` does not rule it out), otherwise wasm32. A
   * deployment that ships no wasm/pkg64 falls back to wasm32 as well.
   */
  async loadMainWasmPackage() {
    const requested = getRequestedWasmVariant();
    let plan = resolveWasmVariantPlan({ requested });
    let loaded = null;
    let memory64Failure = null;

    let wasm32Reason = null;

    if (plan.main === WASM_VARIANT_64) {
      try {
        loaded = await loadWasmPackage(WASM_VARIANT_64);
      } catch (error) {
        console.warn("[WASM] memory64 package unavailable, using wasm32:", error);
        memory64Failure = getErrorMessage(error);
        plan = resolveWasmVariantPlan({ requested: WASM_VARIANT_32 });
        wasm32Reason = WASM32_REASON_UNAVAILABLE;
      }
    } else {
      wasm32Reason = supportsMemory64()
        ? WASM32_REASON_PINNED
        : WASM32_REASON_UNSUPPORTED;
      if (requested === WASM_VARIANT_64) {
        memory64Failure = "This browser does not support WebAssembly memory64";
      }
    }
    loaded ??= await loadWasmPackage(WASM_VARIANT_32);

    this.wasmModule = loaded.wasmModule;
    this.wasmExports = loaded.wasmExports;
    this.wasmVariantPlan = plan;
    this.wasmAddressBits = getWasmAddressBits(this.wasmModule);
    this.wasmModule.set_speculative_growth_limit_pages?.(
      Math.floor(this.getWasmLinearMemoryLimitBytes() / (64 * 1024)),
    );
    this.wasm32Reason = wasm32Reason;
    document.documentElement.dataset.wasmMain = plan.main;
    document.documentElement.dataset.wasmWorker = plan.worker;
    if (memory64Failure && requested === WASM_VARIANT_64) {
      this.addDiagnostic(
        "warning",
        "memory64 unavailable",
        `${memory64Failure} Using the wasm32 build, limited to 4 GiB.`,
      );
    }
  }

  createLayerContextMenu() {
    const menu = document.createElement("div");
    menu.className = "layer-context-menu";
    menu.id = "layer-context-menu";
    menu.setAttribute("role", "menu");
    menu.setAttribute("aria-label", "Layer actions");
    menu.hidden = true;

    const itemGroups = [
      [
        { action: "show-all", icon: "eye", label: "Show All" },
        { action: "hide-all", icon: "eye-off", label: "Hide All" },
      ],
      [
        { action: "show-top", icon: "panel-top", label: "Show Top" },
        { action: "show-bottom", icon: "panel-bottom", label: "Show Bottom" },
      ],
      [
        { action: "rename-layer", icon: "pencil", label: "Rename Layer" },
        { action: "edit-composite", icon: "settings-2", label: "Edit Composite" },
        { action: "composite-union", icon: "combine", label: "Apply Union" },
        { action: "composite-intersection", icon: "scan", label: "Apply Intersection" },
        { action: "composite-difference", icon: "minus", label: "Apply Difference" },
        { action: "select-visible-area", icon: "mouse-pointer-2", label: "Select Visible Area" },
      ],
      [
        {
          action: "invert-layer",
          icon: "contrast",
          label: "Invert Layer",
          checkable: true,
        },
        {
          action: "delete-layer",
          icon: "trash-2",
          label: "Delete Layer",
          danger: true,
        },
      ],
    ];

    for (const [groupIndex, group] of itemGroups.entries()) {
      if (groupIndex > 0) {
        const separator = document.createElement("div");
        separator.className = "layer-context-menu-separator";
        separator.setAttribute("role", "separator");
        menu.appendChild(separator);
      }

      for (const item of group) {
        const button = document.createElement("button");
        button.type = "button";
        button.className = item.danger
          ? "layer-context-menu-item danger"
          : "layer-context-menu-item";
        button.dataset.layerMenuAction = item.action;
        button.setAttribute("role", item.checkable ? "menuitemcheckbox" : "menuitem");

        const icon = document.createElement("i");
        icon.setAttribute("data-lucide", item.icon);
        const label = document.createElement("span");
        label.textContent = item.label;
        button.append(icon, label);
        menu.appendChild(button);
        this.layerContextMenuButtons.set(item.action, button);
      }
    }

    menu.addEventListener("click", (event) => {
      const button = event.target instanceof Element
        ? event.target.closest("[data-layer-menu-action]")
        : null;
      if (!button || button.disabled) return;

      event.preventDefault();
      event.stopPropagation();
      this.runLayerContextMenuAction(button.dataset.layerMenuAction);
    });
    this.dropZone.appendChild(menu);
    return menu;
  }

  showLayerContextMenu({ layerId, clientX, clientY, trigger = null }) {
    if (this.draggedLayerId || this.isRendererBusy()) return;

    const layer = this.layers.find((candidate) => candidate.id === layerId);
    if (!layer) {
      this.closeLayerContextMenu();
      return;
    }

    if (!this.layerContextMenu.hidden) {
      this.closeLayerContextMenu();
    }

    this.layerContextMenuLayerId = layerId;
    this.layerContextMenuRestoreLayerId = layerId;
    this.layerContextMenuTrigger = trigger instanceof HTMLElement ? trigger : null;
    this.layerContextMenuTrigger?.setAttribute("aria-expanded", "true");
    this.layerContextMenu.setAttribute("aria-label", `${layer.name} actions`);
    this.syncLayerContextMenuState(layer);
    this.positionLayerContextMenu(clientX, clientY);
  }

  syncLayerContextMenuState(layer) {
    this.setLayerContextMenuItemDisabled("delete-layer", !layer);
    const isComposite = isCompositeLayer(layer);
    const renameButton = this.layerContextMenuButtons.get("rename-layer");
    if (renameButton) renameButton.hidden = isComposite;
    this.setLayerContextMenuItemDisabled("rename-layer", !layer || isComposite);
    const canInvert = this.canInvertLayer(layer);
    this.setLayerContextMenuItemDisabled("invert-layer", !canInvert);
    const invertButton = this.layerContextMenuButtons.get("invert-layer");
    if (invertButton) {
      invertButton.title =
        isCompositeLayer(layer) && !layer.inverted && !canInvert
          ? "Composite inversion needs a board outline or finite fallback bounds."
          : "";
    }
    this.setLayerContextMenuItemChecked("invert-layer", Boolean(layer?.inverted));
    for (const action of [
      "edit-composite",
      "composite-union",
      "composite-intersection",
      "composite-difference",
      "select-visible-area",
    ]) {
      const button = this.layerContextMenuButtons.get(action);
      if (button) button.hidden = !isComposite;
      this.setLayerContextMenuItemDisabled(action, !isComposite);
    }
  }

  setLayerContextMenuItemDisabled(action, disabled) {
    const button = this.layerContextMenuButtons.get(action);
    if (!button) return;

    button.disabled = Boolean(disabled);
    button.setAttribute("aria-disabled", disabled ? "true" : "false");
  }

  setLayerContextMenuItemChecked(action, checked) {
    const button = this.layerContextMenuButtons.get(action);
    if (!button) return;

    button.classList.toggle("active", Boolean(checked));
    button.setAttribute("aria-checked", checked ? "true" : "false");
  }

  positionLayerContextMenu(clientX, clientY) {
    const menu = this.layerContextMenu;
    if (!menu) return;

    menu.hidden = false;
    menu.classList.add("open");
    menu.style.visibility = "hidden";
    menu.style.left = "0px";
    menu.style.top = "0px";

    const rect = menu.getBoundingClientRect();
    const viewportWidth = window.innerWidth || document.documentElement.clientWidth;
    const viewportHeight =
      window.innerHeight || document.documentElement.clientHeight;
    const left = Math.max(
      LAYER_CONTEXT_MENU_MARGIN_PX,
      Math.min(
        Number(clientX) || LAYER_CONTEXT_MENU_MARGIN_PX,
        viewportWidth - rect.width - LAYER_CONTEXT_MENU_MARGIN_PX,
      ),
    );
    const top = Math.max(
      LAYER_CONTEXT_MENU_MARGIN_PX,
      Math.min(
        Number(clientY) || LAYER_CONTEXT_MENU_MARGIN_PX,
        viewportHeight - rect.height - LAYER_CONTEXT_MENU_MARGIN_PX,
      ),
    );

    menu.style.left = `${left}px`;
    menu.style.top = `${top}px`;
    menu.style.visibility = "";
    this.refreshIcons();

    const firstEnabledButton = menu.querySelector(
      ".layer-context-menu-item:not(:disabled):not([hidden])",
    );
    firstEnabledButton?.focus({ preventScroll: true });
  }

  closeLayerContextMenu({ restoreFocus = false } = {}) {
    if (!this.layerContextMenu || this.layerContextMenu.hidden) return;

    const restoreLayerId = this.layerContextMenuRestoreLayerId;
    const trigger = this.layerContextMenuTrigger;
    trigger?.setAttribute("aria-expanded", "false");
    this.layerContextMenu.hidden = true;
    this.layerContextMenu.classList.remove("open");
    this.layerContextMenuLayerId = null;
    this.layerContextMenuRestoreLayerId = null;
    this.layerContextMenuTrigger = null;
    if (restoreFocus) this.focusLayerActionButton(restoreLayerId, trigger);
  }

  focusLayerActionButton(layerId, preferred = null) {
    requestAnimationFrame(() => {
      if (this.isRendererBusy()) {
        this.pendingViewerFocusRestore = { type: "layer", layerId };
        return;
      }
      if (preferred?.isConnected && !preferred.disabled) {
        this.pendingViewerFocusRestore = null;
        preferred.focus({ preventScroll: true });
        return;
      }
      const row = Array.from(this.layerList.querySelectorAll(".layer-item")).find(
        (candidate) => candidate.dataset.layerId === layerId,
      );
      const target = row?.querySelector(".layer-menu-btn:not(:disabled)");
      if (target) {
        this.pendingViewerFocusRestore = null;
        target.focus({ preventScroll: true });
      } else {
        this.focusCreateCompositeButton();
      }
    });
  }

  focusCreateCompositeButton() {
    requestAnimationFrame(() => {
      if (this.isRendererBusy()) {
        this.pendingViewerFocusRestore = { type: "create-composite" };
        return;
      }
      const target =
        this.layerList.querySelector(".layer-create-composite button:not(:disabled)") ??
        (!this.selectFilesBtn.disabled ? this.selectFilesBtn : null) ??
        (!this.drawerToggleBtn.disabled ? this.drawerToggleBtn : null);
      if (!target) return;
      this.pendingViewerFocusRestore = null;
      target.focus({ preventScroll: true });
    });
  }

  restorePendingViewerFocus(rendererBusy = this.isRendererBusy()) {
    if (rendererBusy || !this.pendingViewerFocusRestore) return;
    const pending = this.pendingViewerFocusRestore;
    this.pendingViewerFocusRestore = null;
    if (pending.type === "layer") {
      this.focusLayerActionButton(pending.layerId);
    } else if (pending.type === "layer-control") {
      this.focusLayerControl(pending.layerId, pending.selector);
    } else if (pending.type === "element") {
      this.focusViewerElement(pending.element);
    } else {
      this.focusCreateCompositeButton();
    }
  }

  captureViewerFocusRestore(element = document.activeElement) {
    if (!(element instanceof HTMLElement)) return null;
    const layerRow = element.closest(".layer-item[data-layer-id]");
    if (layerRow) {
      const selector = [".layer-color-picker", ".layer-checkbox", ".layer-menu-btn"]
        .find((candidate) => element.matches(candidate));
      if (selector) {
        return {
          type: "layer-control",
          layerId: layerRow.dataset.layerId,
          selector,
        };
      }
    }
    if (element.closest(".layer-create-composite")) {
      return { type: "create-composite" };
    }
    return { type: "element", element };
  }

  focusLayerControl(layerId, selector) {
    requestAnimationFrame(() => {
      if (this.isRendererBusy()) {
        this.pendingViewerFocusRestore = { type: "layer-control", layerId, selector };
        return;
      }
      const row = Array.from(this.layerList.querySelectorAll(".layer-item")).find(
        (candidate) => candidate.dataset.layerId === layerId,
      );
      const target = row?.querySelector(`${selector}:not(:disabled)`);
      if (target) {
        this.pendingViewerFocusRestore = null;
        target.focus({ preventScroll: true });
      } else {
        this.focusLayerActionButton(layerId);
      }
    });
  }

  restoreViewerFocusTarget(target) {
    if (!target) {
      this.focusCreateCompositeButton();
    } else if (target.type === "layer-control") {
      this.focusLayerControl(target.layerId, target.selector);
    } else if (target.type === "create-composite") {
      this.focusCreateCompositeButton();
    } else {
      this.focusViewerElement(target.element);
    }
  }

  focusViewerElement(element) {
    requestAnimationFrame(() => {
      if (this.isRendererBusy()) {
        this.pendingViewerFocusRestore = { type: "element", element };
        return;
      }
      if (element?.isConnected && !element.disabled && !element.closest?.("[inert]")) {
        this.pendingViewerFocusRestore = null;
        element.focus({ preventScroll: true });
      } else {
        this.focusCreateCompositeButton();
      }
    });
  }

  handleLayerContextMenuPointerDown(event) {
    if (
      this.layerContextMenu?.hidden ||
      !(event.target instanceof Node) ||
      this.layerContextMenu.contains(event.target)
    ) {
      return;
    }

    this.closeLayerContextMenu();
  }

  handleLayerContextMenuKeyDown(event) {
    if (this.layerContextMenu?.hidden) return;

    if (event.key === "Escape") {
      event.preventDefault();
      this.closeLayerContextMenu({ restoreFocus: true });
      return;
    }

    if (event.key === "Tab") {
      event.preventDefault();
      this.closeLayerContextMenu({ restoreFocus: true });
      return;
    }

    if (event.key !== "ArrowDown" && event.key !== "ArrowUp") {
      return;
    }

    const buttons = Array.from(
      this.layerContextMenu.querySelectorAll(
        ".layer-context-menu-item:not(:disabled):not([hidden])",
      ),
    );
    if (buttons.length === 0) return;

    event.preventDefault();
    const activeIndex = buttons.indexOf(document.activeElement);
    const direction = event.key === "ArrowDown" ? 1 : -1;
    const nextIndex =
      activeIndex === -1
        ? 0
        : (activeIndex + direction + buttons.length) % buttons.length;
    buttons[nextIndex].focus({ preventScroll: true });
  }

  handleDocumentContextMenu(event) {
    if (
      this.layerContextMenu?.hidden ||
      !(event.target instanceof Node) ||
      this.layerList.contains(event.target) ||
      this.layerContextMenu.contains(event.target)
    ) {
      return;
    }

    this.closeLayerContextMenu();
  }

  runLayerContextMenuAction(action) {
    const layerId = this.layerContextMenuLayerId;
    const layer = this.layers.find((candidate) => candidate.id === layerId);
    this.closeLayerContextMenu();
    let restoreFocus = true;

    switch (action) {
      case "show-all":
        this.selectAllLayerCheckboxes();
        break;
      case "hide-all":
        this.unselectAllLayerCheckboxes();
        break;
      case "show-top":
        this.selectLayersByFilter("top");
        break;
      case "show-bottom":
        this.selectLayersByFilter("bottom");
        break;
      case "invert-layer":
        if (this.canInvertLayer(layer)) {
          this.updateLayerInverted(layer, !layer.inverted);
        }
        break;
      case "rename-layer":
        if (layer && !isCompositeLayer(layer)) {
          restoreFocus = false;
          void this.renameLayer(layer).finally(() => this.focusLayerActionButton(layerId));
        }
        break;
      case "edit-composite":
        if (isCompositeLayer(layer)) {
          restoreFocus = false;
          void this.editCompositeLayer(layer).finally(() =>
            this.focusLayerActionButton(layerId));
        }
        break;
      case "composite-union":
        if (isCompositeLayer(layer)) this.applyCompositePreset(layer, "union");
        break;
      case "composite-intersection":
        if (isCompositeLayer(layer)) this.applyCompositePreset(layer, "intersection");
        break;
      case "composite-difference":
        if (isCompositeLayer(layer)) this.applyCompositePreset(layer, "difference");
        break;
      case "select-visible-area":
        if (isCompositeLayer(layer)) {
          restoreFocus = false;
          if (!this.startCompositeSelection(layer)) {
            this.focusLayerActionButton(layerId);
          }
        }
        break;
      case "delete-layer":
        if (layerId) {
          restoreFocus = false;
          void this.deleteLayer(layerId).finally(() =>
            this.focusLayerActionButton(layerId));
        }
        break;
      default:
        break;
    }
    if (restoreFocus) this.focusLayerActionButton(layerId);
  }

  canInvertLayer(layer) {
    if (!layer || isDrillLayer(layer)) return false;
    if (isCompositeLayer(layer) && !layer.inverted) {
      return Boolean(this.getCompositeOutlineSource(layer));
    }
    return true;
  }

  createWebGlContext() {
    const gl = this.canvas.getContext("webgl2", {
      preserveDrawingBuffer: true,
      stencil: true,
    });
    if (!gl) {
      throw new Error("WebGL2 not supported");
    }
    return gl;
  }

  createWebGlProcessor() {
    this.gl = this.createWebGlContext();
    this.refreshMsaaSupport();
    this.wasmProcessor = new this.wasmModule.GerberProcessor();
    this.wasmProcessor.init(this.gl);
    this.configureWasmProcessorOptions(this.wasmProcessor);
  }

  createStagedWasmProcessor() {
    if (!this.gl || this.isWebGlContextLost) {
      throw new Error("WebGL renderer is not available");
    }

    const processor = new this.wasmModule.GerberProcessor();
    try {
      processor.init(this.gl);
      this.configureWasmProcessorOptions(processor);
      processor.resize();
      return processor;
    } catch (error) {
      this.disposeWasmProcessorInstance(processor, "staged processor");
      throw error;
    }
  }

  createInteractionProcessor() {
    if (!this.gl || this.isWebGlContextLost) {
      throw new Error("WebGL renderer is not available");
    }

    const processor = new this.wasmModule.GerberProcessor();
    try {
      processor.init(this.gl);
      this.configureWasmProcessorOptions(processor, {
        interactionsEnabled: true,
      });
      processor.resize();
      return processor;
    } catch (error) {
      this.disposeWasmProcessorInstance(processor, "interaction processor");
      throw error;
    }
  }

  configureWasmProcessorOptions(
    processor,
    { interactionsEnabled = this.interactionsEnabled } = {},
  ) {
    if (typeof processor?.set_preserve_arc_regions === "function") {
      processor.set_preserve_arc_regions(this.preserveArcRegions);
    }

    if (typeof processor?.set_arc_tessellation_quality === "function") {
      processor.set_arc_tessellation_quality(this.getArcTessellationQualityLevel());
    }

    if (typeof processor?.set_minimum_feature_pixels === "function") {
      processor.set_minimum_feature_pixels(this.minimumFeaturePixels);
    }

    if (typeof processor?.set_anti_aliasing === "function") {
      processor.set_anti_aliasing(this.antiAliasing);
    }
    if (typeof processor?.set_msaa_samples === "function") {
      processor.set_msaa_samples(this.msaaSamples ?? 4);
    } else if (this.antiAliasing && (this.msaaSamples ?? 4) !== 4) {
      throw new Error("MSAA sample selection requires an updated WASM module.");
    }

    if (typeof processor?.set_interactions_enabled === "function") {
      processor.set_interactions_enabled(interactionsEnabled);
    }
  }

  disableProcessorInteractions(processor) {
    if (typeof processor?.set_interactions_enabled === "function") {
      processor.set_interactions_enabled(false);
    }
  }

  normalizePersistedParserOptions() {
    let nextPreserveArcRegions = this.preserveArcRegions;
    let nextArcTessellationQuality = this.arcTessellationQuality;

    if (
      !nextPreserveArcRegions &&
      typeof this.wasmProcessor?.set_preserve_arc_regions !== "function"
    ) {
      nextPreserveArcRegions = true;
    }

    if (
      nextArcTessellationQuality !== "normal" &&
      typeof this.wasmProcessor?.set_arc_tessellation_quality !== "function"
    ) {
      nextArcTessellationQuality = "normal";
    }

    if (
      nextPreserveArcRegions === this.preserveArcRegions &&
      nextArcTessellationQuality === this.arcTessellationQuality
    ) {
      return;
    }

    this.preserveArcRegions = nextPreserveArcRegions;
    this.arcTessellationQuality = nextArcTessellationQuality;
    this.viewerOptionsStore.set("preserveArcRegions", this.preserveArcRegions);
    this.viewerOptionsStore.set(
      "arcTessellationQuality",
      this.arcTessellationQuality,
    );
    this.configureWasmProcessorOptions(this.wasmProcessor);
  }

  ensureParserOptionsSupported({
    preserveArcRegions = this.preserveArcRegions,
    arcTessellationQuality = this.arcTessellationQuality,
  } = {}, processor = this.wasmProcessor) {
    if (
      !preserveArcRegions &&
      typeof processor?.set_preserve_arc_regions !== "function"
    ) {
      throw new Error("Region arc options require an updated WASM module");
    }

    if (
      !preserveArcRegions &&
      arcTessellationQuality !== "normal" &&
      typeof processor?.set_arc_tessellation_quality !== "function"
    ) {
      throw new Error("Arc tessellation quality requires an updated WASM module");
    }
  }

  resizeCanvas({
    allowProcessorResize = false,
    preserveViewState = null,
    commitDrawerLayout = false,
    skipProcessorResize = false,
    targetSize = null,
  } = {}) {
    this.flushLazyViewportRender();
    this.drawerController.syncLayout({ commitLayout: commitDrawerLayout });

    const nextSize = targetSize ?? this.getCanvasBackingSize();
    const previousSize = {
      width: this.canvas.width,
      height: this.canvas.height,
    };
    const sizeChanged =
      previousSize.width !== nextSize.width ||
      previousSize.height !== nextSize.height;

    const canResizeProcessor =
      !skipProcessorResize &&
      sizeChanged &&
      this.wasmProcessor &&
      !this.isWebGlContextLost &&
      (!this.isRestoringWebGlContext || allowProcessorResize);
    if (canResizeProcessor) {
      let canvasChangedForLegacyResize = false;
      try {
        if (typeof this.wasmProcessor.resize_to === "function") {
          // Allocate the replacement FBO set before changing the drawing
          // buffer. Rust commits resize_to atomically, so an allocation error
          // leaves both the canvas and renderer on their previous dimensions.
          this.wasmProcessor.resize_to(nextSize.width, nextSize.height);
        } else {
          this.canvas.width = nextSize.width;
          this.canvas.height = nextSize.height;
          canvasChangedForLegacyResize = true;
          this.wasmProcessor.resize();
        }
      } catch (error) {
        if (canvasChangedForLegacyResize) {
          this.canvas.width = previousSize.width;
          this.canvas.height = previousSize.height;
        }
        const message = getErrorMessage(error);
        console.error("[Render] Failed to resize renderer:", error);
        this.addDiagnostic("error", "Resize failed", message);
        this.restoreCanvasViewState(preserveViewState);
        this.requestRender();
        return false;
      }
    }

    if (sizeChanged) {
      this.canvas.width = nextSize.width;
      this.canvas.height = nextSize.height;
    }
    if (canResizeProcessor && this.interactionProcessor) {
      try {
        if (typeof this.interactionProcessor.resize_to === "function") {
          this.interactionProcessor.resize_to(nextSize.width, nextSize.height);
        } else {
          this.interactionProcessor.resize?.();
        }
      } catch (error) {
        this.disableFeaturePickingForCurrentDocument(
          "Feature picking failed",
          `Picking data could not be resized: ${getErrorMessage(error)}`,
          { abandon: isFatalWasmRuntimeError(error) },
        );
      }
    }

    this.restoreCanvasViewState(preserveViewState);
    if (this.compositeSelectionPresets) {
      this.compositeSelectionPresets.scrollLeft = this.compositeSelectionPresets.scrollWidth;
    }
    this.requestRender();
    return true;
  }

  getCanvasBackingSize() {
    const rect = this.canvas.getBoundingClientRect();
    const pixelRatio = Math.min(window.devicePixelRatio || 1, 2);
    return {
      width: Math.max(1, Math.round(rect.width * pixelRatio)),
      height: Math.max(1, Math.round(rect.height * pixelRatio)),
    };
  }

  setupEventListeners() {
    this.canvas.addEventListener(
      "webglcontextlost",
      (e) => this.handleWebGlContextLost(e),
      { passive: false },
    );
    this.canvas.addEventListener("webglcontextrestored", () => {
      void this.handleWebGlContextRestored();
    });

    // File input
    this.selectFilesBtn.addEventListener("click", () => {
      this.openFilePicker();
    });

    this.emptyUploadBtn.addEventListener("click", () => {
      this.openFilePicker();
    });

    this.fileInput.addEventListener("change", (e) => {
      if (e.target.files.length > 0) {
        this.startFileUpload(e.target.files);
      }
    });

    // Fit view button
    this.fitViewBtn.addEventListener("click", () => {
      this.fitView();
    });

    this.flipHorizontalBtn.addEventListener("click", () => {
      this.toggleViewFlip("x");
    });

    this.flipVerticalBtn.addEventListener("click", () => {
      this.toggleViewFlip("y");
    });

    this.canvasThemeToggle.addEventListener("click", () => {
      this.toggleCanvasTheme();
    });

    this.screenshotBtn.addEventListener("click", () => {
      this.openScreenshotDialog();
    });
    this.screenshotForm.addEventListener("submit", (e) => {
      e.preventDefault();
      if (this.isExportingScreenshot || this.isRendererBusy()) return;

      const options = {
        includeBackground: this.screenshotBackgroundToggle.checked,
        scale: this.getSelectedScreenshotScale(),
      };
      void this.exportScreenshot(options)
        .then((exported) => {
          if (exported) {
            this.closeScreenshotDialog();
          }
        })
        .catch((error) => {
          this.showError(`Failed to export screenshot: ${getErrorMessage(error)}`);
        });
    });
    this.screenshotScaleSelect.addEventListener("change", () => {
      this.updateScreenshotResolutionPreview();
    });
    this.screenshotCancelBtn.addEventListener("click", () => {
      if (this.isExportingScreenshot) {
        this.screenshotExporter.cancelExport();
        return;
      }
      this.closeScreenshotDialog();
    });
    this.screenshotDismissBtn.addEventListener("click", () => {
      if (this.isExportingScreenshot) return;
      this.closeScreenshotDialog();
    });
    this.screenshotDialog.addEventListener("click", (e) => {
      if (e.target === this.screenshotDialog && !this.isExportingScreenshot) {
        this.closeScreenshotDialog();
      }
    });
    this.screenshotDialog.addEventListener("cancel", (e) => {
      if (this.isExportingScreenshot) {
        e.preventDefault();
        this.screenshotExporter.cancelExport();
      }
    });
    this.screenshotDialog.addEventListener("keydown", (event) => {
      if (event.key !== "Tab") return;
      const focusable = Array.from(
        this.screenshotDialog.querySelectorAll(
          'button:not(:disabled), input:not(:disabled), select:not(:disabled), textarea:not(:disabled), [tabindex]:not([tabindex="-1"])',
        ),
      ).filter((element) => !element.closest("[hidden]"));
      if (focusable.length === 0) return;
      const first = focusable[0];
      const last = focusable.at(-1);
      if (
        !this.screenshotDialog.contains(document.activeElement) ||
        (event.shiftKey && document.activeElement === first) ||
        (!event.shiftKey && document.activeElement === last)
      ) {
        event.preventDefault();
        (event.shiftKey ? last : first).focus({ preventScroll: true });
      }
    });

    this.rulerToggleBtn.addEventListener("click", () => {
      this.toggleRuler();
    });

    this.rulerClearBtn.addEventListener("click", () => {
      this.clearRulerMeasurements();
    });

    this.measurementUnitToggle.addEventListener("click", () => {
      this.toggleMeasurementUnit();
    });

    this.fullscreenBtn.addEventListener("click", () => {
      this.toggleFullscreen();
    });

    document.addEventListener("fullscreenchange", () => {
      this.updateFullscreenState();
      this.triggerCanvasResize();
    });
    document.addEventListener(
      "pointerdown",
      (event) => this.handleLayerContextMenuPointerDown(event),
      true,
    );
    document.addEventListener("keydown", (event) =>
      this.handleLayerContextMenuKeyDown(event),
    );
    document.addEventListener("keydown", (event) =>
      this.handleCompositeSelectionKeyDown(event),
    );
    document.addEventListener(
      "contextmenu",
      (event) => this.handleDocumentContextMenu(event),
      true,
    );
    document.addEventListener(
      "scroll",
      () => this.closeLayerContextMenu(),
      true,
    );
    window.addEventListener("resize", () => this.closeLayerContextMenu());

    // Layer control buttons
    this.selectAllBtn.addEventListener("click", () => {
      this.selectAllLayerCheckboxes();
    });

    this.selectTopBtn.addEventListener("click", () => {
      this.selectLayersByFilter("top");
    });

    this.selectBottomBtn.addEventListener("click", () => {
      this.selectLayersByFilter("bottom");
    });

    this.unselectAllBtn.addEventListener("click", () => {
      this.unselectAllLayerCheckboxes();
    });

    this.clearAllBtn.addEventListener("click", () => {
      this.clearAllLayers();
    });

    this.toolbarClearAllBtn.addEventListener("click", () => {
      this.clearAllLayers();
    });

    this.clearDiagnosticsBtn.addEventListener("click", () => {
      this.clearDiagnostics();
    });

    for (const input of this.getRenderingModeInputs()) {
      input.addEventListener("change", () => {
        if (input.checked) {
          this.setRenderingMode(input.value);
        }
      });
    }

    for (const input of this.getCompositeModeInputs()) {
      input.addEventListener("change", () => {
        if (input.checked) {
          this.setCompositeMode(input.value);
        }
      });
    }

    for (const input of this.getInteractionModeInputs()) {
      input.addEventListener("change", () => {
        if (input.checked) {
          this.setInteractionMode(input.value);
        }
      });
    }

    // Alpha slider
    this.alphaSlider.addEventListener("input", (e) => {
      const alpha = parseInt(e.target.value) / 100;
      this.alphaValue.textContent = `${e.target.value}%`;
      this.updateGlobalAlpha(alpha);
    });

    this.boardOutlineSelect.addEventListener("change", () => {
      this.setBoardOutlineSelection(this.boardOutlineSelect.value);
    });

    this.boardOutlineBoundsMarginInput.addEventListener("change", () => {
      this.setBoardOutlineBoundsMargin(
        this.boardOutlineBoundsMarginInput.value,
      );
    });

    for (const input of this.getBoardOutlineBoundsMarginUnitInputs()) {
      input.addEventListener("change", () => {
        if (input.checked) {
          this.setBoardOutlineBoundsMarginUnit(input.value);
        }
      });
    }

    this.regionArcExactInput.addEventListener("change", () => {
      if (this.regionArcExactInput.checked) {
        void this.setRegionArcMode("exact");
      }
    });

    this.regionArcApproximateInput.addEventListener("change", () => {
      if (this.regionArcApproximateInput.checked) {
        void this.setRegionArcMode("approximate");
      }
    });

    for (const input of this.getArcQualityInputs()) {
      input.addEventListener("change", () => {
        if (input.checked) {
          void this.setArcTessellationQuality(input.value);
        }
      });
    }

    for (const input of this.getAntiAliasingInputs()) {
      input.addEventListener("change", () => {
        if (input.checked) {
          this.setAntiAliasing(
            input.value !== "off",
            input.value === "on" ? 4 : Number(input.value),
          );
        }
      });
    }

    this.gridToggleBtn.addEventListener("click", () => this.setGrid(!this.grid));
    enableDragScroll(this.toolbarButtonBar);

    for (const input of this.getMinimumVisibilityInputs()) {
      input.addEventListener("change", () => {
        if (input.checked) {
          this.setMinimumFeaturePixels(Number(input.value));
        }
      });
    }

    for (const input of this.getDrillOutlineInputs()) {
      input.addEventListener("change", () => {
        if (input.checked) {
          this.setDrillOutlinePixels(Number(input.value));
        }
      });
    }

    for (const input of this.getPthPlatingInputs()) {
      input.addEventListener("change", () => {
        if (input.checked) {
          this.setPthPlatingMicrometers(Number(input.value));
        }
      });
    }

    this.topFilterInput.addEventListener("input", () => {
      this.updateLayerFilter("top", this.topFilterInput.value);
    });

    this.bottomFilterInput.addEventListener("input", () => {
      this.updateLayerFilter("bottom", this.bottomFilterInput.value);
    });

    this.filterSaveBtn.addEventListener("click", () => {
      this.saveLayerFiltersFromInputs();
    });

    this.filterDefaultBtn.addEventListener("click", () => {
      this.setLayerFilters(this.layerFilterStore.getDefaults());
    });

    this.filterRestoreBtn.addEventListener("click", () => {
      this.setLayerFilters(this.layerFilterStore.reload());
    });

    this.notificationCloseBtn.addEventListener("click", () => {
      this.hideNotification();
    });

    // Canvas mouse events
    this.canvas.addEventListener("mousedown", (e) => this.handleMouseDown(e));
    this.canvas.addEventListener("mousemove", (e) => this.handleMouseMove(e));
    this.canvas.addEventListener("mouseup", (e) => this.handleMouseUp(e));
    this.canvas.addEventListener("mouseleave", (e) => this.handleMouseUp(e));
    this.viewerSurface.addEventListener("wheel", (e) => this.handleWheel(e), {
      passive: false,
    });

    // Canvas touch events
    this.canvas.addEventListener("touchstart", (e) => this.handleTouchStart(e), {
      passive: false,
    });
    this.canvas.addEventListener("touchmove", (e) => this.handleTouchMove(e), {
      passive: false,
    });
    this.canvas.addEventListener("touchend", (e) => this.handleTouchEnd(e), {
      passive: false,
    });
    this.canvas.addEventListener("touchcancel", (e) => this.handleTouchEnd(e), {
      passive: false,
    });

    this.drawerController.bindEvents();
    this.drawerController.initialize();
    this.resizeCanvas();
    this.panelTabs.forEach((button) => {
      button.addEventListener("click", () => {
        if (this.compositeSelection) return;
        this.setActivePanel(button.dataset.panelTab);
      });
    });

    this.layerList.addEventListener("dragover", (e) =>
      this.handleLayerListDragOver(e),
    );
    this.layerList.addEventListener("drop", (e) => this.handleLayerDrop(e));
    this.layerList.addEventListener("dragleave", (e) => {
      e.stopPropagation();
      if (!this.layerList.contains(e.relatedTarget)) {
        this.clearLayerDropIndicator();
      }
    });
    this.layerList.addEventListener(
      "touchstart",
      (e) => this.handleLayerTouchStart(e),
      { passive: false },
    );
    this.layerList.addEventListener(
      "touchmove",
      (e) => this.handleLayerTouchMove(e),
      { passive: false },
    );
    this.layerList.addEventListener(
      "touchend",
      (e) => this.handleLayerTouchEnd(e),
      { passive: false },
    );
    this.layerList.addEventListener(
      "touchcancel",
      (e) => this.handleLayerTouchCancel(e),
      { passive: false },
    );
    this.layerList.addEventListener(
      "click",
      (e) => this.suppressLayerClickAfterTouchDrag(e),
      true,
    );

    // File drop events
    this.dropZone.addEventListener("dragover", (e) => this.handleDragOver(e));
    this.dropZone.addEventListener("dragleave", (e) => this.handleDragLeave(e));
    this.dropZone.addEventListener("drop", (e) => this.handleDrop(e));
  }

  handleWebGlContextLost(e) {
    e.preventDefault();
    this.webGlContextGeneration += 1;
    if (this.activeWebGlRestoreState) {
      this.activeWebGlRestoreState.requiresRebuild = true;
    }
    this.invalidateRendererInteractionState();
    // Create/edit/rename results contain layer object references and source IDs
    // from the current renderer generation. Recovery replaces those records,
    // so cancel any pending dialog before its result can be committed stale.
    this.compositeLayerDialog.finish(null);
    this.renameLayerDialog.finish(null);
    if (this.compositeSelection) {
      // GPU calls are no longer valid at this point. The JS layer still owns
      // the original bitset, and restore/rebuild will recreate the renderer
      // definition from that state.
      this.finishCompositeSelection(false, { skipRenderer: true });
    }
    this.clearSelectedFeature({ refresh: false });
    this.isWebGlContextLost = true;
    this.gl = null;
    this.addDiagnostic(
      "warning",
      "WebGL context lost",
      "Waiting for the browser to restore the GPU context.",
    );
    this.renderLayerList();
    this.updateUiState();
  }

  async handleWebGlContextRestored() {
    const generation = this.webGlContextGeneration;
    while (this.webGlRestorePromise) {
      await this.webGlRestorePromise;
      if (
        generation !== this.webGlContextGeneration ||
        !this.isWebGlContextLost
      ) {
        return;
      }
    }

    if (
      generation !== this.webGlContextGeneration ||
      !this.isWebGlContextLost
    ) {
      return;
    }

    let finishRestore = null;
    const restorePromise = new Promise((resolve) => {
      finishRestore = resolve;
    });
    this.webGlRestorePromise = restorePromise;

    this.compositeLayerDialog.finish(null);
    this.renameLayerDialog.finish(null);

    const interruptedWasmRecovery = this.activeWasmRecoveryState;
    const recoveredPendingLayerIds = this.collectPendingLayerRecoveryIds();
    const restoreState = this.activeWebGlRestoreState ?? {
      layerSnapshot: interruptedWasmRecovery
        ? interruptedWasmRecovery.layerSnapshot
        : this.snapshotLayersForRecovery(),
      viewState:
        interruptedWasmRecovery?.viewState ?? this.captureCanvasViewState(),
      nextLayerDomId:
        interruptedWasmRecovery?.nextLayerDomId ?? this.nextLayerDomId,
      nextColorIndex:
        interruptedWasmRecovery?.nextColorIndex ?? this.nextColorIndex,
      requiresRebuild: Boolean(interruptedWasmRecovery),
    };
    this.activeWebGlRestoreState = restoreState;
    const { layerSnapshot, viewState } = restoreState;
    const ownsRestore = () => generation === this.webGlContextGeneration;

    this.isRestoringWebGlContext = true;
    this.updateUiState();
    let restoredPendingLayerRecords = false;

    try {
      if (this.isRecoveringWasmProcessor) {
        await this.waitForWasmProcessorRecovery();
      }
      if (!ownsRestore()) return;
      this.gl = this.createWebGlContext();
      this.refreshMsaaSupport();
      this.isWebGlContextLost = false;
      if (!this.wasmProcessor && !interruptedWasmRecovery) {
        throw new Error("No parsed layer data available for WebGL restore");
      }
      try {
        if (restoreState.requiresRebuild || interruptedWasmRecovery) {
          throw new Error(
            "WebGL context was lost while the renderer was rebuilding",
          );
        }
        if (!ownsRestore()) return;
        this.drawerController.syncLayout();
        const restoreCanvasSize = this.getCanvasBackingSize();
        const restoredAtTargetSize =
          typeof this.wasmProcessor.restore_context_with_size === "function";
        if (restoredAtTargetSize) {
          this.wasmProcessor.restore_context_with_size(
            this.gl,
            restoreCanvasSize.width,
            restoreCanvasSize.height,
          );
        } else {
          this.wasmProcessor.restore_context(this.gl);
        }
        this.wasmProcessor.set_anti_aliasing?.(this.antiAliasing);
        this.wasmProcessor.set_msaa_samples?.(this.msaaSamples);
        if (!ownsRestore()) return;
        this.synchronizeCompositeBitsetsAfterCachedRestore(
          layerSnapshot,
          this.wasmProcessor,
        );
        if (!ownsRestore()) return;
        try {
          if (
            restoredAtTargetSize &&
            typeof this.interactionProcessor?.restore_context_with_size === "function"
          ) {
            this.interactionProcessor.restore_context_with_size(
              this.gl,
              restoreCanvasSize.width,
              restoreCanvasSize.height,
            );
          } else {
            this.interactionProcessor?.restore_context?.(this.gl);
          }
        } catch (interactionRestoreError) {
          this.disableFeaturePickingForCurrentDocument(
            "Feature picking failed",
            `Picking data could not be restored after WebGL context recovery: ${getErrorMessage(interactionRestoreError)}`,
            { abandon: isFatalWasmRuntimeError(interactionRestoreError) },
          );
        }
        if (!ownsRestore()) return;
        this.resizeCanvas({
          allowProcessorResize: true,
          preserveViewState: viewState,
          skipProcessorResize: restoredAtTargetSize,
          targetSize: restoreCanvasSize,
        });
        if (!ownsRestore()) return;
        // Cached-context restore keeps pending renderer IDs valid. Leave those
        // records in the loader so it can commit them and build interactions.
        this.layers = layerSnapshot.filter(
          (layer) => !recoveredPendingLayerIds.has(layer.id),
        );
      } catch (restoreError) {
        if (!ownsRestore()) return;
        const rebuilt = await this.rebuildWebGlProcessorFromSnapshot(
          layerSnapshot,
          viewState,
          restoreError,
          { ownsRestore },
        );
        if (!rebuilt || !ownsRestore()) return;
        restoredPendingLayerRecords = true;
      }

      if (!ownsRestore()) return;
      this.nextLayerDomId = restoreState.nextLayerDomId;
      this.nextColorIndex = restoreState.nextColorIndex;
      this.activeWasmRecoveryState = null;
      this.activeWebGlRestoreState = null;
      this.renderLayerList();
    } catch (error) {
      if (!ownsRestore()) return;
      this.isWebGlContextLost = true;
      const message = getErrorMessage(error);
      console.error("[Render] Failed to restore WebGL context:", error);
      this.addDiagnostic("error", "WebGL restore failed", message);
      this.showError(`Failed to restore WebGL context: ${message}`);
    } finally {
      if (this.webGlRestorePromise === restorePromise) {
        this.webGlRestorePromise = null;
        this.isRestoringWebGlContext = false;
      }
      if (ownsRestore() && restoredPendingLayerRecords) {
        this.clearRecoveredPendingLayerRecords(recoveredPendingLayerIds);
      }
      finishRestore?.();
      this.renderLayerList();
      this.updateUiState();
      this.requestRender();
    }
  }

  async rebuildWebGlProcessorFromSnapshot(
    layerSnapshot,
    viewState,
    restoreError,
    { ownsRestore = () => true } = {},
  ) {
    if (!ownsRestore()) return false;
    this.addDiagnostic(
      "warning",
      "WebGL renderer rebuilt",
      `Rebuilding layers after WebGL restore could not reuse cached geometry: ${getErrorMessage(restoreError)}`,
    );

    this.disposeWasmProcessor({ abandon: true });
    this.disposeInteractionProcessor({ abandon: true });
    this.featurePickingAvailable = false;
    this.layers = [];
    this.clearSelectedFeature({ refresh: false });
    this.createWebGlProcessor();
    this.disableProcessorInteractions(this.wasmProcessor);
    this.isWebGlContextLost = false;
    this.resizeCanvas({ allowProcessorResize: true, preserveViewState: viewState });
    const processor = this.wasmProcessor;

    for (const layer of layerSnapshot) {
      if (!ownsRestore() || processor !== this.wasmProcessor) return false;
      try {
        const restored = await this.restoreLayerFromSnapshot(layer, {
          processor,
          ownsRestore: () =>
            ownsRestore() && processor === this.wasmProcessor,
        });
        if (!restored || !ownsRestore() || processor !== this.wasmProcessor) {
          return false;
        }
      } catch (layerError) {
        if (!ownsRestore() || processor !== this.wasmProcessor) return false;
        const message = getErrorMessage(layerError);
        console.error(`[WebGL] Failed to restore layer ${layer.name}:`, layerError);
        this.addDiagnostic("error", `Restore failed: ${layer.name}`, message);
        if (isFatalWasmRuntimeError(layerError)) throw layerError;
      }
    }
    return ownsRestore() && processor === this.wasmProcessor;
  }

  synchronizeCompositeBitsetsAfterCachedRestore(
    layerSnapshot,
    processor = this.wasmProcessor,
  ) {
    const composites = layerSnapshot.filter(
      (layer) => isCompositeLayer(layer) && hasRendererLayerId(layer.layerId),
    );
    if (composites.length === 0) return;
    if (typeof processor?.set_composite_visible_bits !== "function") {
      throw new Error(
        "Composite context recovery requires an updated WASM module.",
      );
    }
    for (const layer of composites) {
      // Selection edits live in Rust so toggles can update one LUT byte. A
      // context loss cancels that draft without making another GPU call, so
      // restore the authoritative JS snapshot before the cached renderer is
      // allowed to draw again.
      processor.set_composite_visible_bits(
        layer.layerId,
        layer.visibleBitset,
      );
    }
  }

  refreshIcons() {
    if (window.lucide) {
      window.lucide.createIcons();
    }
  }

  setLayerFilters(filters) {
    this.layerFilterStore.set(filters);
    this.syncFilterInputs();
  }

  getParseOptions({ forceInteractions = false } = {}) {
    return {
      preserveArcRegions: this.preserveArcRegions,
      arcTessellationQuality: this.getArcTessellationQualityLevel(),
      interactionsEnabled:
        this.interactionsEnabled &&
        (forceInteractions || this.featurePickingAvailable),
    };
  }

  getRenderOptions() {
    return {
      minimumFeaturePixels: this.minimumFeaturePixels,
      antiAliasing: this.antiAliasing,
      msaaSamples: this.msaaSamples,
      boardOutlineBoundsMarginMm: this.boardOutlineBoundsMarginMm,
      drillOutlinePixels: this.drillOutlinePixels,
      pthPlatingMicrometers: this.pthPlatingMicrometers,
      compositeMode: this.compositeMode,
    };
  }

  getArcTessellationQualityLevel() {
    return ARC_TESSELLATION_QUALITY_LEVELS[this.arcTessellationQuality] ?? 1;
  }

  getArcQualityInputs() {
    return [
      this.arcQualityLowInput,
      this.arcQualityNormalInput,
      this.arcQualityHighInput,
    ];
  }

  getMinimumVisibilityInputs() {
    return [
      this.minimumVisibilityOffInput,
      this.minimumVisibility1Input,
      this.minimumVisibility2Input,
    ];
  }

  getAntiAliasingInputs() {
    return [
      this.antiAliasingOffInput,
      this.antiAliasingOnInput,
      this.antiAliasing8Input,
      this.antiAliasing16Input,
    ];
  }

  refreshMsaaSupport() {
    const gl = this.gl;
    const color = gl.getInternalformatParameter(gl.RENDERBUFFER, gl.R8, gl.SAMPLES);
    const stencil = gl.getInternalformatParameter(
      gl.RENDERBUFFER, gl.STENCIL_INDEX8, gl.SAMPLES,
    );
    this.supportedMsaaSamples = [4, 8, 16].filter(
      (samples) => color?.includes(samples) && stencil?.includes(samples),
    );
    if (this.antiAliasing && !this.supportedMsaaSamples.includes(this.msaaSamples)) {
      const samples = this.supportedMsaaSamples.filter(
        (value) => value <= this.msaaSamples,
      ).at(-1);
      this.antiAliasing = samples !== undefined;
      this.msaaSamples = samples ?? 4;
      this.viewerOptionsStore.set("antiAliasing", this.antiAliasing);
      this.viewerOptionsStore.set("msaaSamples", this.msaaSamples);
    }
  }

  isAntiAliasingInputUnsupported(input) {
    return input.value !== "off" && this.supportedMsaaSamples !== undefined &&
      !this.supportedMsaaSamples.includes(input.value === "on" ? 4 : Number(input.value));
  }

  getBoardOutlineBoundsMarginUnitInputs() {
    return [
      this.boardOutlineBoundsMarginUnitMmInput,
      this.boardOutlineBoundsMarginUnitInchInput,
    ];
  }

  getDrillOutlineInputs() {
    return [
      this.drillOutlineOffInput,
      this.drillOutline1Input,
      this.drillOutline2Input,
      this.drillOutline3Input,
    ];
  }

  getPthPlatingInputs() {
    return [
      this.pthPlating10Input,
      this.pthPlating20Input,
      this.pthPlating30Input,
      this.pthPlating40Input,
      this.pthPlating50Input,
    ];
  }

  getRenderingModeInputs() {
    return [this.renderingModeLazyInput, this.renderingModeRealtimeInput];
  }

  getCompositeModeInputs() {
    return [this.compositeModeBlendInput, this.compositeModeStackInput];
  }

  getInteractionModeInputs() {
    return [this.interactionModeOnInput, this.interactionModeOffInput];
  }

  syncRenderingModeControls() {
    const renderingModeDisabled =
      this.isRendererBusy() || this.isViewportGestureActive();
    for (const input of this.getRenderingModeInputs()) {
      input.checked = input.value === this.renderingMode;
      input.disabled = renderingModeDisabled;
    }
  }

  syncOptionControls() {
    this.syncRenderingModeControls();

    for (const input of this.getCompositeModeInputs()) {
      input.checked = input.value === this.compositeMode;
      input.disabled = this.isRendererBusy();
    }

    this.syncInteractionModeControls();

    this.regionArcExactInput.checked = this.preserveArcRegions;
    this.regionArcApproximateInput.checked = !this.preserveArcRegions;

    for (const input of this.getArcQualityInputs()) {
      input.checked = input.value === this.arcTessellationQuality;
      input.disabled = this.preserveArcRegions || this.isRendererBusy();
    }

    for (const input of this.getMinimumVisibilityInputs()) {
      input.checked = Number(input.value) === this.minimumFeaturePixels;
      input.disabled = this.isRendererBusy();
    }

    for (const input of this.getAntiAliasingInputs()) {
      input.checked =
        input.value === "off"
          ? !this.antiAliasing
          : this.antiAliasing &&
            (input.value === "on" ? 4 : Number(input.value)) === this.msaaSamples;
      input.disabled = this.isRendererBusy() || this.isAntiAliasingInputUnsupported(input);
    }

    // The grid is an overlay drawn outside the renderer, so it stays
    // available while the renderer is busy.
    this.gridToggleBtn.setAttribute("aria-pressed", String(this.grid));
    const gridLabel = this.grid ? "Disable grid" : "Enable grid";
    this.gridToggleBtn.setAttribute("aria-label", gridLabel);
    this.gridToggleBtn.title = gridLabel;

    this.syncBoardOutlineBoundsMarginControl();

    for (const input of this.getDrillOutlineInputs()) {
      input.checked = Number(input.value) === this.drillOutlinePixels;
      input.disabled = this.isRendererBusy();
    }

    for (const input of this.getPthPlatingInputs()) {
      input.checked = Number(input.value) === this.pthPlatingMicrometers;
      input.disabled = this.isRendererBusy();
    }
  }

  syncInteractionModeControls(rendererBusy = this.isRendererBusy()) {
    const mode = this.interactionsOptionEnabled
      ? INTERACTION_MODE_ON
      : INTERACTION_MODE_OFF;
    for (const input of this.getInteractionModeInputs()) {
      input.checked = input.value === mode;
      input.disabled = rendererBusy;
    }
  }

  syncBoardOutlineBoundsMarginControl(rendererBusy = this.isRendererBusy()) {
    this.boardOutlineBoundsMarginInput.value =
      formatBoardOutlineBoundsMarginInputValue(
        this.boardOutlineBoundsMarginMm,
        this.boardOutlineBoundsMarginUnit,
      );
    this.boardOutlineBoundsMarginInput.step =
      this.boardOutlineBoundsMarginUnit === BOARD_OUTLINE_BOUNDS_MARGIN_UNIT_INCH
        ? "0.001"
        : "0.1";
    this.boardOutlineBoundsMarginInput.disabled = rendererBusy;
    for (const input of this.getBoardOutlineBoundsMarginUnitInputs()) {
      input.checked = input.value === this.boardOutlineBoundsMarginUnit;
      input.disabled = rendererBusy;
    }
  }

  syncFilterInputs() {
    this.topFilterInput.value = this.layerFilterStore.get("top");
    this.bottomFilterInput.value = this.layerFilterStore.get("bottom");
  }

  syncBoardOutlineSelect() {
    const currentValue = this.boardOutlineSelection;
    const outlineLayers = this.layers.filter(isGerberLayer);
    const validValues = new Set([
      BOARD_OUTLINE_AUTO,
      BOARD_OUTLINE_BOUNDS,
      ...outlineLayers.map((layer) => layer.id),
    ]);
    if (!validValues.has(this.boardOutlineSelection)) {
      this.boardOutlineSelection = BOARD_OUTLINE_AUTO;
    }

    const duplicateNames = new Set(
      outlineLayers
        .map((layer) => layer.name)
        .filter(
          (name, index, names) => names.indexOf(name) !== names.lastIndexOf(name),
        ),
    );
    const options = [
      { value: BOARD_OUTLINE_AUTO, label: "Auto" },
      { value: BOARD_OUTLINE_BOUNDS, label: "Bounds" },
      ...outlineLayers.map((layer) => ({
        value: layer.id,
        label: duplicateNames.has(layer.name)
          ? `${layer.name} (${layer.id.slice(-8)})`
          : layer.name,
      })),
    ];
    this.boardOutlineSelect.replaceChildren(
      ...options.map((option) => {
        const element = document.createElement("option");
        element.value = option.value;
        element.textContent = option.label;
        return element;
      }),
    );
    this.boardOutlineSelect.value = this.boardOutlineSelection;
    this.boardOutlineSelect.disabled = this.isRendererBusy() || this.layers.length === 0;
    this.syncBoardOutlineStatus();

    if (currentValue !== this.boardOutlineSelection) {
      if (!this.clearAllInvertedLayerCaches()) return;
      this.requestRender();
    }
  }

  syncBoardOutlineStatus() {
    let statusText = "";
    if (this.layers.length === 0) {
      statusText = "No layers";
      this.setBoardOutlineStatusText(statusText);
      return;
    }
    const boundsStatusLabel = this.getBoardOutlineBoundsStatusLabel();

    if (this.boardOutlineSelection === BOARD_OUTLINE_AUTO) {
      const outlineLayer = this.findAutomaticBoardOutlineLayer();
      if (outlineLayer) {
        const selfFallback = outlineLayer.inverted
          ? `, self uses ${boundsStatusLabel}`
          : "";
        statusText = `Auto outline: ${outlineLayer.name}${selfFallback}`;
      } else {
        statusText = `Auto fallback: ${boundsStatusLabel}`;
      }
      this.setBoardOutlineStatusText(statusText);
      return;
    }

    if (this.boardOutlineSelection === BOARD_OUTLINE_BOUNDS) {
      statusText = `Selected: ${boundsStatusLabel}`;
      this.setBoardOutlineStatusText(statusText);
      return;
    }

    const selectedLayer = this.layers.find(
      (layer) => layer.id === this.boardOutlineSelection,
    );
    if (selectedLayer) {
      const selfFallback = selectedLayer.inverted
        ? `, self uses ${boundsStatusLabel}`
        : "";
      statusText = `Selected outline: ${selectedLayer.name}${selfFallback}`;
    }
    this.setBoardOutlineStatusText(statusText);
  }

  getBoardOutlineBoundsStatusLabel() {
    const bounds = this.getVisibleGerberBounds();
    if (!bounds) {
      return "Bounds unavailable";
    }
    return `Bounds, margin ${this.getBoardOutlineBoundsMarginStatusLabel()}`;
  }

  getBoardOutlineBoundsMarginStatusLabel() {
    return `${formatBoardOutlineBoundsMarginInputValue(
      this.boardOutlineBoundsMarginMm,
      this.boardOutlineBoundsMarginUnit,
    )} ${this.boardOutlineBoundsMarginUnit}`;
  }

  setBoardOutlineStatusText(text) {
    if (this.boardOutlineStatus.textContent !== text) {
      this.boardOutlineStatus.textContent = text;
    }
  }

  setBoardOutlineSelection(value) {
    if (this.isRendererBusy()) {
      this.syncBoardOutlineSelect();
      return;
    }
    const nextValue = String(value ?? BOARD_OUTLINE_AUTO);
    const validLayer = this.layers.some(
      (layer) => isGerberLayer(layer) && layer.id === nextValue,
    );
    if (
      nextValue !== BOARD_OUTLINE_AUTO &&
      nextValue !== BOARD_OUTLINE_BOUNDS &&
      !validLayer
    ) {
      this.boardOutlineSelection = BOARD_OUTLINE_AUTO;
    } else {
      this.boardOutlineSelection = nextValue;
    }

    if (!this.invalidateCompositeRendererDefinitions()) {
      this.syncBoardOutlineSelect();
      this.updateUiState();
      return;
    }
    if (!this.clearAllInvertedLayerCaches()) {
      this.syncBoardOutlineSelect();
      this.updateUiState();
      return;
    }
    for (const layer of this.layers) {
      if (isCompositeLayer(layer)) {
        layer.outlineFallbackForKey = null;
        layer.outlineFallbackWarningKey = null;
      }
    }
    this.syncBoardOutlineSelect();
    this.requestRender();
    this.updateUiState();
  }

  setRenderingMode(mode) {
    if (!RENDERING_MODE_VALUES.has(mode)) {
      this.syncOptionControls();
      return;
    }
    if (mode === this.renderingMode) {
      return;
    }
    if (this.isRendererBusy() || this.isViewportGestureActive()) {
      this.syncOptionControls();
      return;
    }

    this.renderingMode = mode;
    this.viewerOptionsStore.set("renderingMode", this.renderingMode);
    this.syncOptionControls();

    if (this.isRealtimeRendering()) {
      this.flushLazyViewportRender();
    }

    this.updateUiState();
  }

  isRealtimeRendering() {
    return this.renderingMode === RENDERING_MODE_REALTIME;
  }

  shouldRenderViewportRealtime() {
    return Boolean(this.compositeSelection) || this.isRealtimeRendering();
  }

  setCompositeMode(mode) {
    if (!COMPOSITE_MODE_VALUES.has(mode)) {
      this.syncOptionControls();
      return;
    }
    if (mode === this.compositeMode) {
      return;
    }
    if (this.isRendererBusy()) {
      this.syncOptionControls();
      return;
    }

    this.compositeMode = mode;
    this.viewerOptionsStore.set("compositeMode", this.compositeMode);
    this.syncOptionControls();
    this.renderLayerList();
    this.requestRender();
    this.updateUiState();
  }

  setInteractionMode(mode) {
    if (!INTERACTION_MODE_VALUES.has(mode)) {
      this.syncOptionControls();
      return;
    }
    if (this.isRendererBusy()) {
      this.syncOptionControls();
      return;
    }

    const nextEnabled = mode === INTERACTION_MODE_ON;
    if (nextEnabled === this.interactionsOptionEnabled) {
      return;
    }

    this.interactionsOptionEnabled = nextEnabled;
    this.viewerOptionsStore.set(
      "interactionsEnabled",
      this.interactionsOptionEnabled,
    );
    this.syncOptionControls();
    if (this.interactionsOptionEnabled !== this.interactionsEnabled) {
      this.showNotification(
        "Page reload required",
        "info",
        NOTIFICATION_DURATION_MS,
        (messageElement) => {
          messageElement.textContent = "Feature picking setting will apply after page reload.";
        },
      );
    } else {
      this.hideNotification();
    }
    this.updateUiState();
  }

  isStackCompositeMode() {
    return this.compositeMode === COMPOSITE_MODE_STACK;
  }

  updateAlphaControlState(rendererBusy = this.isRendererBusy()) {
    const shouldHide = this.isStackCompositeMode();
    const alphaControl = this.alphaSlider.closest(".alpha-control");
    if (alphaControl) {
      alphaControl.hidden = shouldHide;
    }
    this.alphaSlider.disabled = rendererBusy || shouldHide;
  }

  isViewportGestureActive() {
    return (
      this.isPanning ||
      this.isTouching ||
      this.isViewportTransformActive ||
      this.isLazyViewportPreviewActive()
    );
  }

  async setRegionArcMode(mode) {
    const nextPreserveArcRegions = mode !== "approximate";
    if (nextPreserveArcRegions === this.preserveArcRegions) {
      return;
    }
    if (this.isRendererBusy()) {
      this.syncOptionControls();
      return;
    }

    const previousPreserveArcRegions = this.preserveArcRegions;
    try {
      this.ensureParserOptionsSupported({
        preserveArcRegions: nextPreserveArcRegions,
        arcTessellationQuality: this.arcTessellationQuality,
      });

      this.preserveArcRegions = nextPreserveArcRegions;
      this.syncOptionControls();

      if (this.layers.length > 0) {
        await this.rebuildLayersForParserOptions();
      } else {
        this.configureWasmProcessorOptions(this.wasmProcessor);
      }
      this.viewerOptionsStore.set(
        "preserveArcRegions",
        this.preserveArcRegions,
      );
      this.showNotification(
        "Options updated",
        "info",
        NOTIFICATION_DURATION_MS,
        (messageElement) => {
          messageElement.textContent = "Region arc rendering mode was applied.";
        },
      );
    } catch (error) {
      this.preserveArcRegions = previousPreserveArcRegions;
      this.syncOptionControls();
      this.viewerOptionsStore.set(
        "preserveArcRegions",
        this.preserveArcRegions,
      );
      this.configureWasmProcessorOptions(this.wasmProcessor);
      this.showError(`Failed to apply region arc option: ${getErrorMessage(error)}`);
    } finally {
      this.updateUiState();
    }
  }

  async setArcTessellationQuality(quality) {
    if (!(quality in ARC_TESSELLATION_QUALITY_LEVELS)) {
      this.syncOptionControls();
      return;
    }
    if (quality === this.arcTessellationQuality) {
      return;
    }
    if (this.preserveArcRegions || this.isRendererBusy()) {
      this.syncOptionControls();
      return;
    }

    const previousQuality = this.arcTessellationQuality;
    try {
      this.ensureParserOptionsSupported({
        preserveArcRegions: this.preserveArcRegions,
        arcTessellationQuality: quality,
      });

      this.arcTessellationQuality = quality;
      this.syncOptionControls();

      if (this.layers.length > 0) {
        await this.rebuildLayersForParserOptions();
      } else {
        this.configureWasmProcessorOptions(this.wasmProcessor);
      }
      this.viewerOptionsStore.set(
        "arcTessellationQuality",
        this.arcTessellationQuality,
      );
      this.showNotification(
        "Options updated",
        "info",
        NOTIFICATION_DURATION_MS,
        (messageElement) => {
          messageElement.textContent = "Arc tessellation quality was applied.";
        },
      );
    } catch (error) {
      this.arcTessellationQuality = previousQuality;
      this.syncOptionControls();
      this.viewerOptionsStore.set(
        "arcTessellationQuality",
        this.arcTessellationQuality,
      );
      this.configureWasmProcessorOptions(this.wasmProcessor);
      this.showError(`Failed to apply arc quality option: ${getErrorMessage(error)}`);
    } finally {
      this.updateUiState();
    }
  }

  setMinimumFeaturePixels(pixels) {
    if (!MINIMUM_FEATURE_PIXEL_VALUES.has(pixels)) {
      this.syncOptionControls();
      return;
    }
    if (pixels === this.minimumFeaturePixels) {
      return;
    }
    if (this.isRendererBusy()) {
      this.syncOptionControls();
      return;
    }

    const previousPixels = this.minimumFeaturePixels;
    this.minimumFeaturePixels = pixels;
    this.syncOptionControls();
    this.viewerOptionsStore.set(
      "minimumFeaturePixels",
      this.minimumFeaturePixels,
    );

    try {
      if (typeof this.wasmProcessor?.set_minimum_feature_pixels === "function") {
        this.wasmProcessor.set_minimum_feature_pixels(this.minimumFeaturePixels);
      }
      this.requestRender();
    } catch (error) {
      this.minimumFeaturePixels = previousPixels;
      this.syncOptionControls();
      this.viewerOptionsStore.set(
        "minimumFeaturePixels",
        this.minimumFeaturePixels,
      );
      this.configureWasmProcessorOptions(this.wasmProcessor);
      this.showError(`Failed to apply minimum line width: ${getErrorMessage(error)}`);
    } finally {
      this.updateUiState();
    }
  }

  setAntiAliasing(enabled, samples = this.msaaSamples) {
    const next = enabled === true;
    const nextSamples = next ? samples : this.msaaSamples;
    if (![4, 8, 16].includes(nextSamples)) {
      throw new TypeError("MSAA samples must be 4, 8 or 16");
    }
    if (next && this.supportedMsaaSamples !== undefined &&
        !this.supportedMsaaSamples.includes(nextSamples)) {
      this.syncOptionControls();
      return;
    }
    if (next === this.antiAliasing && nextSamples === this.msaaSamples) {
      return;
    }
    if (this.isRendererBusy()) {
      this.syncOptionControls();
      return;
    }

    const previous = this.antiAliasing;
    const previousSamples = this.msaaSamples;
    this.antiAliasing = next;
    this.msaaSamples = nextSamples;
    this.syncOptionControls();
    this.viewerOptionsStore.set("antiAliasing", this.antiAliasing);
    this.viewerOptionsStore.set("msaaSamples", this.msaaSamples);

    try {
      if (typeof this.wasmProcessor?.set_anti_aliasing === "function") {
        this.wasmProcessor.set_anti_aliasing(this.antiAliasing);
      }
      if (typeof this.wasmProcessor?.set_msaa_samples === "function") {
        this.wasmProcessor.set_msaa_samples(this.msaaSamples);
      } else if (this.antiAliasing && this.msaaSamples !== 4) {
        throw new Error("MSAA sample selection requires an updated WASM module.");
      }
      this.requestRender();
    } catch (error) {
      this.antiAliasing = previous;
      this.msaaSamples = previousSamples;
      this.syncOptionControls();
      this.viewerOptionsStore.set("antiAliasing", this.antiAliasing);
      this.viewerOptionsStore.set("msaaSamples", this.msaaSamples);
      this.configureWasmProcessorOptions(this.wasmProcessor);
      this.showError(`Failed to apply anti-aliasing: ${getErrorMessage(error)}`);
    } finally {
      this.updateUiState();
    }
  }

  setGrid(enabled) {
    const next = enabled === true;
    if (next === this.grid) {
      return;
    }
    this.grid = next;
    this.syncOptionControls();
    this.viewerOptionsStore.set("grid", this.grid);
    this.renderGrid();
  }

  setBoardOutlineBoundsMargin(value) {
    const margin = parseBoardOutlineBoundsMarginInputValue(
      value,
      this.boardOutlineBoundsMarginUnit,
    );
    if (margin === this.boardOutlineBoundsMarginMm) {
      this.syncOptionControls();
      return;
    }
    if (this.isRendererBusy()) {
      this.syncOptionControls();
      return;
    }

    this.boardOutlineBoundsMarginMm = margin;
    this.syncOptionControls();
    this.viewerOptionsStore.set(
      "boardOutlineBoundsMarginMm",
      this.boardOutlineBoundsMarginMm,
    );
    if (
      !this.invalidateBoundsCompositeRendererDefinitions() ||
      !this.clearAllInvertedLayerCaches()
    ) {
      this.updateUiState();
      return;
    }
    this.requestRender();
    this.updateUiState();
  }

  setBoardOutlineBoundsMarginUnit(unit) {
    const nextUnit = normalizeBoardOutlineBoundsMarginUnit(unit);
    if (nextUnit === this.boardOutlineBoundsMarginUnit) {
      this.syncOptionControls();
      return;
    }
    if (this.isRendererBusy()) {
      this.syncOptionControls();
      return;
    }

    this.boardOutlineBoundsMarginUnit = nextUnit;
    this.viewerOptionsStore.set(
      "boardOutlineBoundsMarginUnit",
      this.boardOutlineBoundsMarginUnit,
    );
    this.syncOptionControls();
    this.syncBoardOutlineStatus();
  }

  setDrillOutlinePixels(pixels) {
    if (!DRILL_OUTLINE_PIXEL_VALUES.has(pixels)) {
      this.syncOptionControls();
      return;
    }
    if (pixels === this.drillOutlinePixels) {
      return;
    }
    if (this.isRendererBusy()) {
      this.syncOptionControls();
      return;
    }

    const previousPixels = this.drillOutlinePixels;
    this.drillOutlinePixels = pixels;
    this.syncOptionControls();
    this.viewerOptionsStore.set("drillOutlinePixels", this.drillOutlinePixels);

    try {
      this.applyDrillOutlineStyles();
      this.requestRender();
    } catch (error) {
      this.drillOutlinePixels = previousPixels;
      this.syncOptionControls();
      this.viewerOptionsStore.set("drillOutlinePixels", this.drillOutlinePixels);
      this.configureWasmProcessorOptions(this.wasmProcessor);
      this.applyDrillOutlineStyles();
      this.showError(`Failed to apply drill outline: ${getErrorMessage(error)}`);
    } finally {
      this.updateUiState();
    }
  }

  setPthPlatingMicrometers(micrometers) {
    if (!PTH_PLATING_MICROMETER_VALUES.has(micrometers)) {
      this.syncOptionControls();
      return;
    }
    if (micrometers === this.pthPlatingMicrometers) {
      return;
    }
    if (this.isRendererBusy()) {
      this.syncOptionControls();
      return;
    }

    const previousMicrometers = this.pthPlatingMicrometers;
    this.pthPlatingMicrometers = micrometers;
    this.syncOptionControls();
    this.viewerOptionsStore.set(
      "pthPlatingMicrometers",
      this.pthPlatingMicrometers,
    );

    try {
      this.applyDrillOutlineStyles();
      this.requestRender();
    } catch (error) {
      this.pthPlatingMicrometers = previousMicrometers;
      this.syncOptionControls();
      this.viewerOptionsStore.set(
        "pthPlatingMicrometers",
        this.pthPlatingMicrometers,
      );
      this.configureWasmProcessorOptions(this.wasmProcessor);
      this.applyDrillOutlineStyles();
      this.showError(`Failed to apply PTH plating: ${getErrorMessage(error)}`);
    } finally {
      this.updateUiState();
    }
  }

  getDrillOutlineStyle(layer) {
    if (layer.drillType === NPTH_DRILL_TYPE) {
      return {
        pixels: this.drillOutlinePixels,
        worldMm: 0,
      };
    }

    return {
      pixels: 0,
      worldMm: this.pthPlatingMicrometers / 1000,
    };
  }

  shouldRenderDrillOutline(layer) {
    const style = this.getDrillOutlineStyle(layer);
    return style.pixels > 0 || style.worldMm > 0;
  }

  applyDrillLayerOutlineStyle(layer, processor = this.wasmProcessor) {
    if (!processor || !isDrillLayer(layer)) return;

    const style = this.getDrillOutlineStyle(layer);
    if (typeof processor.set_layer_inner_outline === "function") {
      processor.set_layer_inner_outline(
        layer.outlineLayerId,
        style.pixels,
        style.worldMm,
      );
      this.updateDrillLayerBounds(layer, style);
      return;
    }

    if (style.pixels > 0 || style.worldMm > 0) {
      throw new Error("Drill outline rendering requires an updated WASM module.");
    }
  }

  updateDrillLayerBounds(layer, style = this.getDrillOutlineStyle(layer)) {
    if (!isDrillLayer(layer) || !layer.rawBounds) return;
    layer.bounds = expandBounds(layer.rawBounds, style.worldMm);
  }

  applyDrillOutlineStyles(processor = this.wasmProcessor) {
    if (!processor) return;
    for (const layer of this.layers) {
      this.applyDrillLayerOutlineStyle(layer, processor);
    }
  }

  async rebuildLayersForParserOptions() {
    const layerSnapshot = this.layers.map((layer) =>
      this.createLayerRecoverySnapshot(layer),
    );

    if (
      layerSnapshot.some(
        (layer) =>
          !isCompositeLayer(layer) && typeof layer.sourceContent !== "string",
      )
    ) {
      throw new Error("Reload files before changing parser options.");
    }

    const viewState = this.captureCanvasViewState();
    this.showLoadingModal({
      title: "Applying options",
      stage: "Parsing",
      current: 0,
      total: layerSnapshot.length,
    });

    const serialParser = this.createSerialLayerParser({
      useParseWorker: layerSnapshot.some(isGerberLayer),
    });
    // The parse pass has the bar to itself: the layers are added to the new
    // renderer in a second pass that counts them again.
    const parseProgress = this.createLayerLoadProgress(layerSnapshot.length);
    try {
      const parsedLayers = [];
      try {
        for (const [index, layer] of layerSnapshot.entries()) {
          this.updateLayerLoadModal(parseProgress, {
            index,
            title: "Applying options",
            stage: "Parsing",
            fileName: layer.name,
          });

          if (isCompositeLayer(layer)) {
            parsedLayers.push({ ...layer, parsedLayer: null });
          } else if (layer.kind === DRILL_LAYER_KIND) {
            parsedLayers.push({ ...layer, parsedLayer: null });
          } else {
            try {
              const parseResult = await serialParser.parse(
                layer.sourceContent,
                layer.offset,
                { forceInteractions: true },
                this.createLayerParseProgressHandler(parseProgress, {
                  index,
                  name: layer.name,
                  share: 1,
                }),
              );
              parsedLayers.push({
                ...layer,
                parsedLayer: parseResult.renderPayload,
                interactionPayload: parseResult.interactionPayload,
              });
              // The list owns the payloads now (see the staging loop below).
              parseResult.renderPayload = null;
              parseResult.interactionPayload = null;
            } catch (error) {
              this.handleLayerLoadError(layer.name, error);
              throw new Error(
                `Failed to apply options because ${layer.name} could not be parsed: ${getErrorMessage(error)}`,
              );
            }
          }
          this.markLayerLoadComplete(parseProgress, index);
        }
      } finally {
        serialParser.dispose();
      }

      let stagedProcessor = null;
      const stagedLayers = [];
      const nextLayerDomId = this.nextLayerDomId;
      const nextColorIndex = this.nextColorIndex;
      try {
        stagedProcessor = this.createStagedWasmProcessor();

        for (const [index, layer] of parsedLayers.entries()) {
          this.updateLoadingModal({
            title: "Applying options",
            stage: "Loading",
            fileName: layer.name,
            current: index,
            total: parsedLayers.length,
          });

          let layerRecord;
          if (isCompositeLayer(layer)) {
            layerRecord = {
              ...layer,
              layerId: null,
              rendererDefinitionKey: null,
              sourceIds: [...layer.sourceIds],
              slotSourceIds: [...layer.slotSourceIds],
              visibleBitset: new Uint8Array(layer.visibleBitset),
              renderError: null,
            };
          } else {
            const layerOptions = {
              id: layer.id,
              visible: layer.visible,
              color: layer.color,
              alpha: layer.alpha,
              inverted: layer.inverted,
              sourceContent: layer.sourceContent,
              sourceName: layer.sourceName,
              offset: layer.offset,
              drillType: layer.drillType,
              interactionPayload: layer.interactionPayload,
              skipFatalRecovery: true,
            };
            layerRecord =
              layer.kind === DRILL_LAYER_KIND
                ? await this.createDrillLayerRecord(
                    layer.name,
                    layer.sourceContent,
                    layerOptions,
                    stagedProcessor,
                  )
                : await this.createParsedLayerRecord(
                    layer.name,
                    layer.parsedLayer,
                    layerOptions,
                    stagedProcessor,
                  );
          }
          if (isGerberLayer(layerRecord)) {
            layerRecord.interactionPayload = layer.interactionPayload ?? null;
          }
          // The record owns the picking payload from here, and the render
          // payload is in the staged processor; drop this list's references
          // so the index build can release each payload once it is imported.
          layer.parsedLayer = null;
          layer.interactionPayload = null;
          this.prepareLayerMetadata(layerRecord);
          stagedLayers.push(layerRecord);

          this.updateLoadingModal({
            stage: "Loaded",
            fileName: layer.name,
            current: index + 1,
            total: parsedLayers.length,
          });
        }

        const previousProcessor = this.wasmProcessor;
        this.wasmProcessor = stagedProcessor;
        stagedProcessor = null;
        this.layers = stagedLayers;
        this.disposeInteractionProcessor();
        this.featurePickingAvailable = this.interactionsEnabled;
        this.clearSelectedFeature({ refresh: false });
        this.disposeWasmProcessorInstance(previousProcessor, "previous processor");
        await this.buildInteractionLayersForRecords(stagedLayers, {
          title: "Applying options",
        });
      } catch (error) {
        this.nextLayerDomId = nextLayerDomId;
        this.nextColorIndex = nextColorIndex;
        this.disposeWasmProcessorInstance(stagedProcessor, "staged processor");
        throw error;
      }

      this.restoreCanvasViewState(viewState);
      this.renderLayerList();
      this.requestRender();
    } finally {
      this.hideLoadingModal();
    }
  }

  updateLayerFilter(kind, value) {
    this.layerFilterStore.update(kind, value);
  }

  saveLayerFiltersFromInputs() {
    this.updateLayerFilter("top", this.topFilterInput.value);
    this.updateLayerFilter("bottom", this.bottomFilterInput.value);
    this.layerFilterStore.save();
    this.showNotification(
      "Filters saved",
      "info",
      NOTIFICATION_DURATION_MS,
      (messageElement) => {
        messageElement.textContent = "Layer filter settings were saved.";
      },
    );
  }

  isRendererBusy() {
    return (
      this.isLoadingLayers ||
      this.isWebGlContextLost ||
      this.isRestoringWebGlContext ||
      this.isRecoveringWasmProcessor ||
      this.pendingFatalWasmRecovery ||
      Boolean(this.compositeSelection)
    );
  }

  openFilePicker() {
    if (this.fileInput.disabled || this.isRendererBusy()) return;
    this.fileInput.click();
  }

  updateUiState() {
    const totalLayers = this.layers.length;
    const visibleLayers = this.layers.filter((layer) => layer.visible).length;

    if (this.compositeSelection) {
      this.workspaceStatus.textContent = "Selecting composite areas";
    } else if (this.pendingFatalWasmRecovery || this.isRecoveringWasmProcessor) {
      this.workspaceStatus.textContent = "Rebuilding renderer";
    } else if (this.isLoadingLayers) {
      this.workspaceStatus.textContent = this.loadingWorkspaceStatus;
    } else if (this.isRestoringWebGlContext) {
      this.workspaceStatus.textContent = "Restoring WebGL";
    } else if (this.isWebGlContextLost) {
      this.workspaceStatus.textContent = "WebGL context lost";
    } else {
      this.workspaceStatus.textContent =
        totalLayers === 0
          ? "Ready"
          : `${visibleLayers} visible / ${totalLayers} loaded`;
    }

    const rendererBusy = this.isRendererBusy();
    const compositeSelectionLocked = Boolean(this.compositeSelection);
    if (compositeSelectionLocked && this.activePanel !== "layers") {
      this.setActivePanel("layers");
    }
    for (const button of this.panelTabs) {
      button.disabled = compositeSelectionLocked;
    }
    if (rendererBusy && (this.draggedLayerId || this.layerTouchDrag)) {
      this.cancelLayerReorderGesture();
    }
    this.screenshotExporter?.setRendererUnavailable(rendererBusy);
    this.fileInput.disabled = rendererBusy;
    this.selectFilesBtn.disabled = rendererBusy;
    this.emptyUploadBtn.disabled = rendererBusy;
    this.screenshotBtn.disabled = rendererBusy;
    this.selectAllBtn.disabled = rendererBusy;
    this.selectTopBtn.disabled = rendererBusy;
    this.selectBottomBtn.disabled = rendererBusy;
    this.unselectAllBtn.disabled = rendererBusy;
    this.flipHorizontalBtn.disabled = rendererBusy;
    this.flipVerticalBtn.disabled = rendererBusy;
    this.canvasThemeToggle.disabled = rendererBusy;
    this.fullscreenBtn.disabled = rendererBusy;
    this.rulerToggleBtn.disabled = rendererBusy;
    this.rulerClearBtn.disabled =
      rendererBusy ||
      (this.measurements.length === 0 && this.rulerStartPoint === null);
    this.measurementUnitToggle.disabled = rendererBusy;
    this.updateAlphaControlState(rendererBusy);
    this.syncBoardOutlineSelect();
    this.clearAllBtn.disabled = rendererBusy || totalLayers === 0;
    this.toolbarClearAllBtn.disabled = rendererBusy || totalLayers === 0;
    this.updateEmptyLayerListActionState(rendererBusy);
    this.syncRenderingModeControls();
    for (const input of this.getCompositeModeInputs()) {
      input.disabled = rendererBusy;
    }
    this.syncInteractionModeControls(rendererBusy);
    this.regionArcExactInput.disabled = rendererBusy;
    this.regionArcApproximateInput.disabled = rendererBusy;
    for (const input of this.getArcQualityInputs()) {
      input.disabled = rendererBusy || this.preserveArcRegions;
    }
    for (const input of this.getMinimumVisibilityInputs()) {
      input.disabled = rendererBusy;
    }
    for (const input of this.getAntiAliasingInputs()) {
      input.disabled = rendererBusy || this.isAntiAliasingInputUnsupported(input);
    }
    this.syncBoardOutlineBoundsMarginControl(rendererBusy);
    for (const input of this.getDrillOutlineInputs()) {
      input.disabled = rendererBusy;
    }
    for (const input of this.getPthPlatingInputs()) {
      input.disabled = rendererBusy;
    }

    this.visibleLayerCount.textContent = `${visibleLayers} / ${totalLayers}`;
    this.diagnosticsCount.textContent = String(this.diagnostics.count);
    this.emptyState.classList.toggle(
      "is-hidden",
      totalLayers > 0 || this.isInitialUrlLoading || this.isLoadingLayers,
    );
    this.zoomReadout.textContent = this.formatZoom();
    this.boundsReadout.textContent = this.formatCombinedBounds();
    this.renderDiagnostics();
    this.refreshIcons();
    this.restorePendingViewerFocus(rendererBusy);
  }

  updateEmptyLayerListActionState(disabled) {
    const item = this.layerList.querySelector(".layer-empty-item");
    if (!item) return;

    item.setAttribute("aria-disabled", String(disabled));
    item.tabIndex = disabled ? -1 : 0;
  }

  formatZoom() {
    if (this.layers.length === 0) {
      return "100%";
    }

    const fitZoom = this.getZoomReadoutBaseZoom();
    if (!Number.isFinite(fitZoom) || fitZoom <= 0) {
      return "100%";
    }

    const zoomPercent = (this.camera.zoom / fitZoom) * 100;
    return `${Math.trunc(zoomPercent)}%`;
  }

  getZoomReadoutBaseZoom() {
    return Number.isFinite(this.fitViewZoom) && this.fitViewZoom > 0
      ? this.fitViewZoom
      : this.getFitViewZoom();
  }

  getZoomReadoutRatio() {
    const fitZoom = this.getZoomReadoutBaseZoom();
    if (!Number.isFinite(fitZoom) || fitZoom <= 0) {
      return null;
    }

    return this.camera.zoom / fitZoom;
  }

  formatCombinedBounds() {
    if (this.selectedFeature) {
      return formatSelectedFeatureSummary(this.selectedFeature, {
        unit: this.measurementUnit,
      });
    }

    if (this.layers.length === 0) {
      return "No bounds";
    }

    let minX = Infinity;
    let maxX = -Infinity;
    let minY = Infinity;
    let maxY = -Infinity;

    for (const layer of this.layers) {
      const bounds = this.getLayerDisplayBounds(layer);
      if (!bounds) continue;
      minX = Math.min(minX, bounds.minX);
      maxX = Math.max(maxX, bounds.maxX);
      minY = Math.min(minY, bounds.minY);
      maxY = Math.max(maxY, bounds.maxY);
    }

    if (!isFinite(minX) || !isFinite(maxX) || !isFinite(minY) || !isFinite(maxY)) {
      return "No bounds";
    }

    const width = maxX - minX;
    const height = maxY - minY;
    return formatDimensionPair(width, height, this.measurementUnit);
  }

  setWorkspaceStatus(status) {
    this.workspaceStatus.textContent = status;
  }

  showLoadingModal({
    title = "Loading files",
    stage = "Preparing",
    fileName = "-",
    current = 0,
    total = 0,
    progress = 0,
    indeterminate = false,
  } = {}) {
    const isNewLoadingSession = !this.isLoadingLayers;
    if (isNewLoadingSession) {
      this.loadingModalFocusReturn = this.captureViewerFocusRestore();
      this.compositeLayerDialog.finish(null);
      this.renameLayerDialog.finish(null);
      this.closeLayerContextMenu();
      if (!this.isExportingScreenshot) this.closeScreenshotDialog();
    }
    this.isLoadingLayers = true;
    this.loadingWorkspaceStatus = title;
    this.loadingModal.hidden = false;
    this.loadingModal.setAttribute("aria-busy", "true");
    for (const target of document.querySelectorAll(".top-toolbar, .workspace")) {
      target.inert = true;
    }
    this.updateLoadingModal({
      title,
      stage,
      fileName,
      current,
      total,
      progress,
      indeterminate,
    });
    if (isNewLoadingSession) {
      this.renderLayerList();
      requestAnimationFrame(() => {
        if (this.isLoadingLayers) this.loadingModal.focus({ preventScroll: true });
      });
    }
    this.updateUiState();
  }

  /**
   * `current` of `total` items are done; `partial` adds the part of the
   * items in progress that is done, in items (0.5 is half of one).
   * `showPercent` also writes the bar's value as a percentage, for counts
   * that move within an item.
   */
  updateLoadingModal({
    title = null,
    stage = null,
    fileName = null,
    current = null,
    total = null,
    partial = 0,
    showPercent = false,
    indeterminate = false,
  } = {}) {
    if (title !== null) {
      this.loadingTitle.textContent = title;
      this.loadingWorkspaceStatus = title;
    }
    if (stage !== null) {
      this.loadingStage.textContent = stage;
    }
    if (fileName !== null) {
      this.loadingFileName.textContent = fileName || "-";
    }
    const currentValue = Number.isFinite(current) ? current : null;
    const totalValue = Number.isFinite(total) ? total : null;
    if (currentValue !== null || totalValue !== null) {
      this.loadingProgressCount.textContent =
        `${currentValue ?? 0} / ${totalValue ?? 0}`;
    }

    if (indeterminate) {
      this.loadingProgressBar.removeAttribute("value");
      this.loadingProgressValue.textContent = "";
      this.loadingProgressValue.hidden = true;
      return;
    }

    const partialValue = Number.isFinite(partial) ? partial : 0;
    const progressRatio =
      totalValue && totalValue > 0
        ? ((currentValue ?? 0) + partialValue) / totalValue
        : 0;
    const percent = clampProgress(progressRatio) * 100;
    this.loadingProgressBar.value = Math.round(percent);
    // Rounded down, so 100% means every layer is loaded.
    this.loadingProgressValue.textContent = showPercent
      ? `${Math.floor(percent)}%`
      : "";
    this.loadingProgressValue.hidden = !showPercent;
  }

  hideLoadingModal() {
    const wasLoading = this.isLoadingLayers;
    this.loadingModal.hidden = true;
    this.loadingModal.removeAttribute("aria-busy");
    this.isLoadingLayers = false;
    this.loadingWorkspaceStatus = "Loading files";
    for (const target of document.querySelectorAll(".top-toolbar, .workspace")) {
      target.inert = false;
    }
    if (wasLoading) this.renderLayerList();
    this.updateUiState();
    if (wasLoading) {
      const focusReturn = this.loadingModalFocusReturn;
      this.loadingModalFocusReturn = null;
      this.restoreViewerFocusTarget(focusReturn);
    }
  }

  addDiagnostic(level, title, detail = "") {
    this.diagnostics.add(level, title, detail);
    this.updateUiState();
  }

  renderDiagnostics() {
    this.diagnostics.render();
  }

  clearDiagnostics() {
    this.diagnostics.clear();
    this.updateUiState();
  }

  setActivePanel(panelName) {
    if (!panelName) return;
    if (this.compositeSelection && panelName !== "layers") return;
    this.activePanel = panelName;

    this.panelTabs.forEach((button) => {
      button.classList.toggle("active", button.dataset.panelTab === panelName);
    });

    this.panelSections.forEach((section) => {
      section.classList.toggle("active", section.dataset.panel === panelName);
    });
  }

  getViewScaleX() {
    return getViewScaleX(this.camera);
  }

  getViewScaleY() {
    return getViewScaleY(this.camera);
  }

  toggleViewFlip(axis) {
    if (this.compositeSelection) return;
    this.flushLazyViewportRender();
    const viewportCenter = this.getVisibleCanvasViewportCenter();

    if (axis === "x") {
      this.camera.flipX = !this.camera.flipX;
      this.camera.offsetX = 2 * viewportCenter.x - this.camera.offsetX;
    } else if (axis === "y") {
      this.camera.flipY = !this.camera.flipY;
      this.camera.offsetY = 2 * viewportCenter.y - this.camera.offsetY;
    }

    this.requestRender();
    this.updateViewFlipControls();
  }

  getVisibleCanvasViewportCenter() {
    const viewport = this.getVisibleCanvasViewport();
    if (!viewport) {
      return { x: 0, y: 0 };
    }

    return {
      x: (viewport.left + viewport.right) / 2,
      y: (viewport.top + viewport.bottom) / 2,
    };
  }

  captureCanvasViewState() {
    this.flushLazyViewportRender();
    const rect = this.canvas.getBoundingClientRect();
    if (rect.width === 0 || rect.height === 0 || this.camera.zoom === 0) {
      return null;
    }

    const anchorWorld = this.canvasPointToWorld(rect.left, rect.top);
    if (!anchorWorld) return null;

    return {
      anchorWorld,
      pixelsPerWorld: (Math.min(rect.width, rect.height) * this.camera.zoom) / 2,
      zoomReadoutRatio: this.getZoomReadoutRatio(),
    };
  }

  restoreCanvasViewState(viewState) {
    if (!viewState || !Number.isFinite(viewState.pixelsPerWorld)) return;

    const rect = this.canvas.getBoundingClientRect();
    if (rect.width === 0 || rect.height === 0) return;

    const nextZoom = this.clampZoom(
      (viewState.pixelsPerWorld * 2) / Math.min(rect.width, rect.height),
    );
    this.camera.zoom = nextZoom;

    const anchorCorrected = this.canvasLocalPointToCorrected(0, 0, rect);
    this.camera.offsetX =
      anchorCorrected.x - viewState.anchorWorld.x * this.getViewScaleX();
    this.camera.offsetY =
      anchorCorrected.y - viewState.anchorWorld.y * this.getViewScaleY();

    if (
      Number.isFinite(viewState.zoomReadoutRatio) &&
      viewState.zoomReadoutRatio > 0
    ) {
      this.fitViewZoom = this.camera.zoom / viewState.zoomReadoutRatio;
    }
  }

  updateViewFlipControls() {
    this.flipHorizontalBtn.setAttribute(
      "aria-pressed",
      String(this.camera.flipX),
    );
    this.flipVerticalBtn.setAttribute(
      "aria-pressed",
      String(this.camera.flipY),
    );
  }

  toggleCanvasTheme() {
    if (this.compositeSelection) return;
    this.isCanvasLight = !this.isCanvasLight;
    this.updateCanvasTheme();
    this.requestRender();
  }

  updateCanvasTheme() {
    this.viewerSurface.classList.toggle("canvas-light", this.isCanvasLight);

    const label = this.isCanvasLight
      ? "Switch to black canvas"
      : "Switch to white canvas";
    this.canvasThemeToggle.setAttribute("aria-label", label);
    this.canvasThemeToggle.setAttribute("aria-pressed", String(this.isCanvasLight));
    this.canvasThemeToggle.title = label;
    this.canvasThemeToggle.replaceChildren();

    const icon = document.createElement("i");
    icon.setAttribute("data-lucide", this.isCanvasLight ? "moon" : "sun");
    this.canvasThemeToggle.appendChild(icon);
    this.refreshIcons();
  }

  openScreenshotDialog() {
    if (this.isRendererBusy()) return;
    this.flushLazyViewportRender();
    this.screenshotExporter.openDialog();
  }

  closeScreenshotDialog() {
    this.screenshotExporter.closeDialog();
  }

  getSelectedScreenshotScale() {
    return this.screenshotExporter.getSelectedScale();
  }

  updateScreenshotResolutionPreview() {
    this.flushLazyViewportRender();
    this.screenshotExporter.updateResolutionPreview();
  }

  shouldTileScreenshot(scale) {
    return this.screenshotExporter.shouldTile(scale);
  }

  get isExportingScreenshot() {
    return this.screenshotExporter.isExporting;
  }

  async exportScreenshot({ includeBackground = false, scale = 1 } = {}) {
    if (this.isRendererBusy()) {
      throw new Error("Screenshot export is unavailable while the renderer is busy");
    }
    this.flushLazyViewportRender();
    return this.screenshotExporter.export({ includeBackground, scale });
  }

  drawMeasurementsOnContext(context, renderState = null) {
    drawMeasurementsOnContext(context, {
      measurements: renderState ? renderState.measurements : this.measurements,
      rulerStartPoint: renderState ? renderState.rulerStartPoint : this.rulerStartPoint,
      rulerHoverPoint: renderState ? renderState.rulerHoverPoint : this.rulerHoverPoint,
      worldToCanvasPoint: (point) => this.worldToCanvasPoint(point, renderState),
      unit: renderState ? renderState.measurementUnit : this.measurementUnit,
    });
  }

  toggleRuler() {
    if (this.compositeSelection) return;
    this.isRulerActive = !this.isRulerActive;
    if (!this.isRulerActive) {
      this.resetRulerTouch();
      this.rulerStartPoint = null;
      this.rulerHoverPoint = null;
    }

    this.renderMeasurements();
    this.updateRulerControls();
  }

  clearRulerMeasurements() {
    if (this.compositeSelection) return;
    this.measurements = [];
    this.resetRulerTouch();
    this.rulerStartPoint = null;
    this.rulerHoverPoint = null;
    this.renderMeasurements();
    this.updateRulerControls();
  }

  toggleMeasurementUnit() {
    if (this.compositeSelection) return;
    this.measurementUnit = this.measurementUnit === "mm" ? "inch" : "mm";
    this.updateMeasurementUnitControl();
    this.renderMeasurements();
    this.renderLayerList();
    this.updateUiState();
  }

  updateMeasurementUnitControl() {
    const isInch = this.measurementUnit === "inch";
    const label = isInch
      ? "Show measurements in millimeters"
      : "Show measurements in inches";
    this.measurementUnitToggle.textContent = isInch ? "in" : "mm";
    this.measurementUnitToggle.setAttribute("aria-label", label);
    this.measurementUnitToggle.title = label;
  }

  updateRulerControls() {
    const label = this.isRulerActive ? "Disable ruler" : "Enable ruler";
    this.dropZone.classList.toggle("ruler-active", this.isRulerActive);
    this.rulerToggleBtn.setAttribute("aria-label", label);
    this.rulerToggleBtn.setAttribute("aria-pressed", String(this.isRulerActive));
    this.rulerToggleBtn.title = label;
    this.rulerClearBtn.disabled =
      this.measurements.length === 0 && this.rulerStartPoint === null;
  }

  toggleFullscreen() {
    if (document.fullscreenElement) {
      document.exitFullscreen();
      return;
    }

    this.dropZone.requestFullscreen?.();
  }

  updateFullscreenState() {
    const isFullscreen = Boolean(document.fullscreenElement);
    const label = isFullscreen ? "Exit fullscreen" : "Enter fullscreen";
    this.fullscreenBtn.setAttribute("aria-label", label);
    this.fullscreenBtn.title = label;
    this.fullscreenBtn.replaceChildren();
    const icon = document.createElement("i");
    icon.setAttribute("data-lucide", isFullscreen ? "minimize-2" : "maximize-2");
    this.fullscreenBtn.appendChild(icon);
    this.refreshIcons();
  }

  updateEmptyStateHint() {
    this.emptyFileSizeLimit.textContent =
      `Max ${formatFileSize(MAX_FILE_SIZE_BYTES)} per file`;
  }

  async loadInitialUrlSource({ skip = false } = {}) {
    const sourceUrl = getInitialSourceUrl();
    if (!sourceUrl || skip) {
      this.isInitialUrlLoading = false;
      this.updateUiState();
      return;
    }
    try {
      const repeat = getInitialSourceRepeat();
      const repeatOffset = getInitialSourceRepeatOffset();
      this.isInitialUrlLoading = true;
      this.updateUiState();
      const url = new URL(sourceUrl);
      await this.loadRemoteSource(url, { repeat, repeatOffset });
    } catch (error) {
      this.handleLayerLoadError(sourceUrl, error);
    } finally {
      this.isInitialUrlLoading = false;
      this.updateUiState();
    }
  }

  async loadRemoteSource(url, { repeat = 1, repeatOffset = {} } = {}) {
    this.showLoadingModal({
      title: "Loading remote file",
      stage: "Downloading",
      fileName: url.href,
      indeterminate: true,
    });

    try {
      const file = await fetchRemoteFile(url, {
        onProgress: () => {
          this.updateLoadingModal({
            stage: "Downloading",
            fileName: url.href,
            current: 0,
            total: 0,
            indeterminate: true,
          });
        },
      });
      const layerSources = repeatLayerSources(
        await this.collectLayerSources([file]),
        repeat,
        { offset: repeatOffset },
      );
      if (layerSources.length === 0) {
        this.updateUiState();
        return;
      }

      const results = await this.loadLayerSources(layerSources, {
        title: "Loading remote file",
      });
      const loadedCount = results.filter(Boolean).length;

      if (loadedCount > 0) {
        this.renderLayerList();
        this.fitView();
        this.addDiagnostic("info", "Remote file loaded", `${loadedCount} processed`);
      }
    } finally {
      this.hideLoadingModal();
    }
  }

  async handleFileUpload(files) {
    if (this.isRendererBusy()) {
      this.fileInput.value = "";
      return;
    }

    try {
      const oversizedFiles = [];
      const validFiles = [];

      this.setWorkspaceStatus("Loading files");

      // Validate file sizes
      for (const file of files) {
        if (file.size > MAX_FILE_SIZE_BYTES) {
          oversizedFiles.push({
            name: file.name,
            size: formatFileSize(file.size),
            limit: formatFileSize(MAX_FILE_SIZE_BYTES),
          });
        } else {
          validFiles.push(file);
        }
      }

      // Show warning for oversized files
      if (oversizedFiles.length > 0) {
        this.showFileSizeWarning(oversizedFiles);
      }

      if (validFiles.length > 0) {
        this.showLoadingModal({
          title: "Loading files",
          stage: "Preparing",
          current: 0,
          total: validFiles.length,
        });

        const layerSources = await this.collectLayerSources(validFiles);

        if (layerSources.length > 0) {
          const results = await this.loadLayerSources(layerSources, {
            title: "Loading files",
          });
          const loadedCount = results.filter(Boolean).length;

          if (loadedCount > 0) {
            this.renderLayerList();
            this.fitView();
            this.addDiagnostic("info", "Files loaded", `${loadedCount} processed`);
          }
        }
      }
    } finally {
      this.hideLoadingModal();
      this.updateUiState();
      this.fileInput.value = "";
    }
  }

  startFileUpload(files) {
    void this.handleFileUpload(files).catch((error) => {
      this.handleLayerLoadError("File upload", error);
    });
  }

  async loadLayerSources(layerSources, options = {}) {
    // Marked for the length of the load: if the browser ends the page in the
    // middle, the next start finds the marker (see takeInterruptedLoad).
    markLoadInProgress({
      names: layerSources.map((source) => source.name),
      sourceUrl: this.isInitialUrlLoading ? getInitialSourceUrl() : null,
    });
    try {
      return await this.addLayerSources(layerSources, options);
    } finally {
      clearLoadInProgress();
    }
  }

  async addLayerSources(layerSources, { title = "Loading files" } = {}) {
    this.wasmMemoryExhausted = false;
    if (this.layers.length === 0) {
      this.disposeInteractionProcessor();
      this.featurePickingAvailable = this.interactionsEnabled;
      this.configureWasmProcessorOptions(this.wasmProcessor, {
        interactionsEnabled: this.interactionsEnabled,
      });
    }
    const total = layerSources.length;
    const parseWorkerPool = this.createParseWorkerPool(total);

    if (!parseWorkerPool) {
      return this.loadLayerSourcesSerially(layerSources, { title, total });
    }

    const concurrency = parseWorkerPool.size;
    const progress = this.createLayerLoadProgress(total);
    const parseTasks = this.createLayerParseTasks(layerSources);
    this.showLoadingModal({
      title,
      stage: "Reading",
      current: 0,
      total,
    });

    try {
      return await this.runLayerParsePipeline(layerSources, {
        title,
        total,
        concurrency,
        progress,
        parseWorkerPool,
        parseTasks,
      });
    } catch (error) {
      if (!isParseWorkerUnavailableError(error)) {
        throw error;
      }

      parseWorkerPool.dispose();
      this.addDiagnostic(
        "warning",
        "Parallel parsing unavailable",
        `${getErrorMessage(error)} Falling back to serial parsing.`,
      );
      return this.loadLayerSourcesSerially(layerSources, {
        title,
        total,
        useParseWorker: false,
      });
    } finally {
      parseWorkerPool?.dispose();
    }
  }

  async loadLayerSourcesSerially(
    layerSources,
    {
      title = "Loading files",
      total = layerSources.length,
      useParseWorker = true,
    } = {},
  ) {
    const results = [];
    const serialParser = this.createSerialLayerParser({
      useParseWorker:
        useParseWorker &&
        layerSources.some((source) => !isDrillSource(source)),
    });

    try {
      for (const [index, source] of layerSources.entries()) {
        if (this.wasmMemoryExhausted) {
          results.push(...Array(layerSources.length - index).fill(false));
          break;
        }
        results.push(
          await this.loadLayerSourceSerially(source, {
            index,
            total,
            title,
            serialParser,
          }),
        );
      }
    } finally {
      serialParser.dispose();
    }

    return results;
  }

  /**
   * Whether Gerber layers parse in a worker even where the viewer otherwise
   * parses on the main instance: a single file, a serial fallback, and
   * re-parsing for a parser option. Only the mixed setup
   * needs it, because its memory64 main instance parses up to a third slower
   * than a wasm32 worker.
   */
  parsesOffMainInstance() {
    const plan = this.wasmVariantPlan;
    return Boolean(plan) && plan.main !== plan.worker && typeof Worker !== "undefined";
  }

  /**
   * Parser for code that handles one layer at a time. It parses on the main
   * instance unless `parsesOffMainInstance()` asks for a single worker, and
   * goes back to the main instance if that worker becomes unavailable.
   */
  createSerialLayerParser({ useParseWorker = true } = {}) {
    let parseWorkerPool =
      useParseWorker && this.parsesOffMainInstance()
        ? this.createParseWorkerPool(1)
        : null;
    return {
      parse: async (
        content,
        offset,
        parseOptionOverrides = {},
        onProgress = null,
      ) => {
        if (parseWorkerPool) {
          try {
            return await this.parseLayerContent(
              content,
              offset,
              parseWorkerPool,
              parseOptionOverrides,
              onProgress,
            );
          } catch (error) {
            if (!isParseWorkerUnavailableError(error)) {
              throw error;
            }
            parseWorkerPool.dispose();
            parseWorkerPool = null;
            this.addDiagnostic(
              "warning",
              "Worker parsing unavailable",
              `${getErrorMessage(error)} Parsing on the main instance instead.`,
            );
          }
        }
        return this.parseLayerContent(content, offset, null, parseOptionOverrides);
      },
      dispose: () => {
        parseWorkerPool?.dispose();
        parseWorkerPool = null;
      },
    };
  }

  async collectLayerSources(files) {
    return collectLayerSources(files, {
      onArchiveWarning: (name, message) =>
        this.addDiagnostic("warning", name, message),
      onArchiveInfo: (name, message) => this.addDiagnostic("info", name, message),
      onArchiveError: (name, error) => this.handleLayerLoadError(name, error),
      onArchiveStart: (name) => {
        this.updateLoadingModal({
          stage: "Reading archive",
          fileName: name,
          indeterminate: true,
        });
      },
      onArchiveStage: (name, stage) => {
        this.updateLoadingModal({
          stage,
          fileName: name,
          indeterminate: true,
        });
      },
      odbStepName: getInitialOdbStepName(),
      // ODB++ files compressed with UNIX compress (.Z) are decoded in WASM.
      decompressUnixZ: (bytes, maxOutputBytes) => {
        const decompress = this.wasmModule?.decompress_unix_z;
        if (typeof decompress !== "function") {
          throw new Error("UNIX compress (.Z) files require an updated WASM module");
        }
        return decompress(bytes, maxOutputBytes);
      },
      onFileStart: (name, current, total) => {
        this.updateLoadingModal({
          stage: "Preparing",
          fileName: name,
          current: Math.max(0, current - 1),
          total,
        });
      },
    });
  }

  runLayerParsePipeline(
    layerSources,
    {
      title,
      total,
      concurrency,
      progress,
      parseWorkerPool,
      parseTasks,
    },
  ) {
    const results = Array(total).fill(false);
    const layerRecords = Array(total).fill(null);
    const previousPendingLayerRecords = this.pendingLayerRecordsForRecovery;
    this.pendingLayerRecordsForRecovery = layerRecords;
    let activeTasks = 0;
    let scheduledTasks = 0;
    let completedTasks = 0;
    let isResolved = false;

    return new Promise((resolve, reject) => {
      const restorePendingLayerRecords = () => {
        if (this.pendingLayerRecordsForRecovery === layerRecords) {
          this.pendingLayerRecordsForRecovery = previousPendingLayerRecords;
        }
      };

      const discardLayerRecord = (layerRecord) => {
        if (!layerRecord || typeof this.wasmProcessor?.remove_layer !== "function") {
          return;
        }

        try {
          this.removeWasmLayerRecord(layerRecord);
        } catch (error) {
          console.warn(
            `[Layer] Failed to discard pending layer ${layerRecord.name}:`,
            error,
          );
        }
      };

      const discardPendingLayerRecords = () => {
        for (let index = 0; index < layerRecords.length; index++) {
          discardLayerRecord(layerRecords[index]);
          layerRecords[index] = null;
        }
      };

      const abortWithWorkerFallback = (error) => {
        if (isResolved) {
          return;
        }

        isResolved = true;
        discardPendingLayerRecords();
        restorePendingLayerRecords();
        reject(error);
      };

      const finishIfDone = () => {
        if (isResolved) {
          return;
        }
        // Allow early finish when WASM memory is exhausted and no tasks are running.
        // Un-started tasks will never complete, so we finalize with partial results.
        const memoryExhausted = this.wasmMemoryExhausted && activeTasks === 0;
        if (!memoryExhausted && completedTasks < total) {
          return;
        }

        isResolved = true;
        let didCommitLayer = false;
        const committedLayers = [];
        const previousAutoOutlineId = this.findAutomaticBoardOutlineLayer()?.id ?? null;
        for (let index = 0; index < layerRecords.length; index++) {
          const layerRecord = layerRecords[index];
          if (layerRecord) {
            this.prepareLayerMetadata(layerRecord);
            this.commitLayerMetadata(layerRecord, {
              updateUiState: false,
              invalidateCompositeBounds: false,
            });
            committedLayers.push(layerRecord);
            layerRecords[index] = null;
            didCommitLayer = true;
          }
        }
        const definitionsInvalidated =
          !committedLayers.some(isGerberLayer) ||
          this.invalidateCompositeDefinitionsForGerberSetChange(
            previousAutoOutlineId,
          );
        restorePendingLayerRecords();
        if (!definitionsInvalidated) {
          this.clearInteractionPayloads(committedLayers);
          this.updateUiState();
          resolve(results);
          return;
        }
        void (async () => {
          if (didCommitLayer) {
            this.updateUiState();
            await this.buildInteractionLayersForRecords(committedLayers, {
              title,
            });
          }
          resolve(results);
        })().catch(reject);
      };

      const launchMore = () => {
        if (this.wasmMemoryExhausted) {
          finishIfDone();
          return;
        }
        while (activeTasks < concurrency && scheduledTasks < total) {
          const task = this.pickNextLayerParseTask(parseTasks);
          if (!task) break;

          task.scheduled = true;
          scheduledTasks++;
          const { index, source } = task;
          activeTasks++;

          this.readAndParseLayerSource(source, {
            index,
            title,
            progress,
            parseWorkerPool,
          })
            .then(async (parseResult) => {
              const layerRecord = await this.addParsedLayerSource(parseResult, {
                title,
                progress,
              });
              if (isResolved) {
                discardLayerRecord(layerRecord);
                return;
              }
              if (layerRecord) {
                layerRecords[index] = layerRecord;
                results[index] = true;
              }
            })
            .catch((error) => {
              if (isParseWorkerUnavailableError(error)) {
                abortWithWorkerFallback(error);
                return;
              }
              if (isResolved) {
                return;
              }
              this.markLayerLoadComplete(progress, index);
              this.handleLayerLoadError(source.name, error);
              this.updateLayerLoadModal(progress, {
                index,
                title,
                stage: "Skipped",
                fileName: source.name,
              });
            })
            .finally(() => {
              activeTasks--;
              completedTasks++;
              if (isResolved) {
                return;
              }
              launchMore();
              finishIfDone();
            });
        }

        finishIfDone();
      };

      launchMore();
    });
  }

  createLayerParseTasks(layerSources) {
    return layerSources.map((source, index) => ({
      source,
      index,
      scheduled: false,
    }));
  }

  pickNextLayerParseTask(parseTasks) {
    return parseTasks.find((task) => !task.scheduled) ?? null;
  }

  createLayerLoadProgress(total) {
    return createLayerLoadProgress(total);
  }

  markLayerLoadComplete(progress, index = null) {
    return markLayerLoadComplete(progress, index);
  }

  /**
   * Adding a large layer to the renderer blocks the page for a while; let the
   * browser show the "Rendering" stage first. Smaller layers are added in
   * about a tenth of a second or less and are not worth a frame of waiting.
   */
  async waitForPaintBeforeAddingLayer(renderPayload) {
    if (getTypedArrayBytes(renderPayload) >= SLOW_LAYER_ADD_BYTES) {
      await waitForPaint();
    }
  }

  /**
   * Shows `fields` in the loading modal along with how far `progress` is,
   * as a count of layers and a percentage that includes layers under way.
   */
  updateLayerLoadModal(progress, fields) {
    this.updateLoadingModal(getLayerLoadModalFields(progress, fields));
  }

  /**
   * Progress callback for a worker parse: moves the layer's share of the
   * modal's bar through `share` of it, which is what the parse is of the
   * work counted for one layer, and says when memory64 parses the layer again.
   */
  createLayerParseProgressHandler(
    progress,
    { index, name, share = LAYER_PARSE_SHARE },
  ) {
    return (report) => {
      if (progress.completedIndices.has(index)) return;
      progress.partialLayers.set(
        index,
        share * getParseProgressFraction(report),
      );
      this.updateLayerLoadModal(progress, {
        index,
        stage: getParseStageLabel(report.retry),
        fileName: name,
      });
    };
  }

  createParseWorkerPool(layerCount) {
    let workerCount = getParseWorkerCount(layerCount);
    if (workerCount === 0 && layerCount > 0 && this.parsesOffMainInstance()) {
      workerCount = 1;
    }
    if (workerCount === 0) {
      return null;
    }

    try {
      return new GerberParseWorkerPool(workerCount, {
        wasmVariant: this.wasmVariantPlan?.worker,
        fallbackWasmVariant: this.wasmVariantPlan?.fallbackWorker,
      });
    } catch (error) {
      console.warn("[Parse] Failed to create parse workers:", error);
      this.addDiagnostic(
        "warning",
        "Parallel parsing unavailable",
        getErrorMessage(error),
      );
      return null;
    }
  }

  /**
   * Parses a layer in `parseWorkerPool`, or on the main instance without one.
   * Only a worker parse calls `onProgress` (see GerberParseWorkerPool.parse):
   * the main instance blocks the page until it is done.
   */
  async parseLayerContent(
    content,
    offset,
    parseWorkerPool,
    parseOptionOverrides = {},
    onProgress = null,
  ) {
    const normalizedOffset = normalizeLayerOffset(offset);
    const parseOptions = this.getParseOptions(parseOptionOverrides);

    if (parseWorkerPool) {
      return parseWorkerPool.parse(
        content,
        normalizedOffset,
        { ...parseOptions, kind: parseOptionOverrides.kind },
        onProgress,
      );
    }

    const parsePayloadWithOptions =
      this.wasmModule?.parse_gerber_layer_payload_with_options;
    if (
      parseOptions.interactionsEnabled &&
      typeof parsePayloadWithOptions === "function"
    ) {
      this.reserveWasmInputCapacity(content);
      const payload = parsePayloadWithOptions(
        content,
        normalizedOffset.x,
        normalizedOffset.y,
        parseOptions.preserveArcRegions,
        parseOptions.arcTessellationQuality,
      );
      return {
        renderPayload: payload.renderPayload,
        interactionPayload: payload.interactionPayload ?? null,
        odbDiagnostics: this.takeOdbDiagnostics(),
      };
    }
    if (parseOptions.interactionsEnabled) {
      throw new Error(
        "Interaction parsing requires an updated WASM module",
      );
    }

    const parseWithOptions = this.wasmModule?.parse_gerber_layer_with_options;
    if (typeof parseWithOptions === "function") {
      if (
        parseWithOptions.length < 5 &&
        !parseOptions.preserveArcRegions &&
        parseOptions.arcTessellationQuality !== 1
      ) {
        throw new Error("Arc tessellation quality requires an updated WASM module");
      }
      this.reserveWasmInputCapacity(content);
      return {
        renderPayload: parseWithOptions(
          content,
          normalizedOffset.x,
          normalizedOffset.y,
          parseOptions.preserveArcRegions,
          parseOptions.arcTessellationQuality,
        ),
        interactionPayload: null,
        odbDiagnostics: this.takeOdbDiagnostics(),
      };
    }

    if (
      !parseOptions.preserveArcRegions ||
      typeof this.wasmModule?.parse_gerber_layer !== "function"
    ) {
      throw new Error("Parallel parsing requires an updated WASM module");
    }

    this.reserveWasmInputCapacity(content);
    return {
      renderPayload: this.wasmModule.parse_gerber_layer(
        content,
        normalizedOffset.x,
        normalizedOffset.y,
      ),
      interactionPayload: null,
      odbDiagnostics: this.takeOdbDiagnostics(),
    };
  }

  /**
   * ODB++ layers are parsed in WASM straight from their ODB++ files; the
   * module records what it skipped or approximated for the layer it parsed
   * last. Returns that note (or null) and clears it.
   */
  takeOdbDiagnostics(wasmModule = this.wasmModule) {
    const take = wasmModule?.take_last_odb_diagnostics;
    if (typeof take !== "function") return null;
    const note = take();
    return typeof note === "string" && note !== "" ? note : null;
  }

  reportOdbDiagnostics(name, note) {
    if (note) this.addDiagnostic("warning", name, note);
  }

  /** Notes a layer that ran out of memory in the worker pool and succeeded on retry. */
  reportMemory64Reparse(name, parseResult) {
    if (!parseResult?.fallbackReason) return;
    const message = parseResult.singleWorkerRetry
      ? `Parsed in a single worker after parallel ${parseResult.wasmVariant} parsing ran out of memory: ${parseResult.fallbackReason}`
      : `Parsed with the memory64 build after the wasm32 parser ran out of memory: ${parseResult.fallbackReason}`;
    this.addDiagnostic("warning", name, message);
  }

  async readAndParseLayerSource(
    source,
    {
      index,
      title,
      progress,
      parseWorkerPool,
    },
  ) {
    const { name, readText } = source;

    try {
      this.updateLayerLoadModal(progress, {
        index,
        title,
        stage: "Reading",
        fileName: name,
      });

      const content = await readText(() => {
        this.updateLayerLoadModal(progress, {
          index,
          stage: "Reading",
          fileName: name,
        });
      });
      this.updateLayerLoadModal(progress, {
        index,
        stage: "Reading",
        fileName: name,
      });

      this.updateLayerLoadModal(progress, {
        index,
        stage: "Parsing",
        fileName: name,
      });
      const parseResult = await this.parseLayerContent(
        content,
        source.offset,
        parseWorkerPool,
        { kind: source.kind },
        this.createLayerParseProgressHandler(progress, { index, name }),
      );
      const {
        renderPayload,
        interactionPayload = null,
        odbDiagnostics = null,
      } = parseResult;
      this.reportOdbDiagnostics(name, odbDiagnostics);
      this.reportMemory64Reparse(name, parseResult);
      progress.partialLayers.set(index, LAYER_PARSE_SHARE);
      this.updateLayerLoadModal(progress, {
        index,
        stage: getParseStageLabel(Boolean(parseResult.fallbackReason)),
        fileName: name,
      });

      return {
        ok: true,
        index,
        name,
        kind: source.kind,
        parsedLayer: renderPayload,
        interactionPayload,
        sourceContent: content,
        offset: source.offset,
      };
    } catch (error) {
      if (isParseWorkerUnavailableError(error)) {
        throw error;
      }
      this.handleLayerLoadError(name, error);
      progress.partialLayers.delete(index);
      this.updateLayerLoadModal(progress, {
        index,
        stage: "Skipped",
        fileName: name,
      });
      return {
        ok: false,
        index,
        name,
      };
    }
  }

  async loadLayerSourceSerially(
    source,
    { index = 0, total = 1, title = "Loading files", serialParser = null } = {},
  ) {
    const { name, readText } = source;
    // The layers before this one are loaded.
    const progress = this.createLayerLoadProgress(total);
    progress.completedLayers = index;

    try {
      this.updateLayerLoadModal(progress, {
        index,
        title,
        stage: "Reading",
        fileName: name,
      });

      const content = await readText(() => {
        this.updateLayerLoadModal(progress, {
          index,
          stage: "Reading",
          fileName: name,
        });
      });

      this.updateLayerLoadModal(progress, {
        index,
        stage: "Parsing",
        fileName: name,
      });
      // Let the browser paint the modal before a parse on the main instance
      // blocks the page.
      await waitForPaint();

      let layerRecord = null;
      if (isDrillSource(source)) {
        layerRecord = await this.addDrillLayer(name, content, {
          offset: source.offset,
        });
      } else {
        let renderPayload = null;
        let interactionPayload = null;
        try {
          const parseResult = serialParser
            ? await serialParser.parse(
                content,
                source.offset,
                {},
                this.createLayerParseProgressHandler(progress, { index, name }),
              )
            : await this.parseLayerContent(content, source.offset, null);
          this.reportOdbDiagnostics(name, parseResult.odbDiagnostics ?? null);
          this.reportMemory64Reparse(name, parseResult);
          renderPayload = parseResult.renderPayload;
          interactionPayload = parseResult.interactionPayload ?? null;
          parseResult.renderPayload = null;
          parseResult.interactionPayload = null;
          progress.partialLayers.set(index, LAYER_PARSE_SHARE);
          this.updateLayerLoadModal(progress, {
            index,
            stage: "Rendering",
            fileName: name,
          });
          await this.waitForPaintBeforeAddingLayer(renderPayload);
          layerRecord = await this.addParsedLayer(name, renderPayload, {
            offset: source.offset,
            sourceContent: content,
          });
          // The renderer has its own copy of the geometry, and the record
          // holds the picking payload only until its index is built.
          renderPayload = null;
          layerRecord.interactionPayload = interactionPayload;
          interactionPayload = null;
          if (
            this.pendingFatalWasmRecovery ||
            this.isRecoveringWasmProcessor ||
            this.isWebGlContextLost
          ) {
            this.clearInteractionPayloads([layerRecord]);
          } else {
            await this.buildInteractionLayersForRecords([layerRecord], { title });
          }
        } finally {
          renderPayload = null;
          interactionPayload = null;
        }
      }
      this.markLayerLoadComplete(progress, index);
      this.updateLayerLoadModal(progress, {
        index,
        stage: "Loaded",
        fileName: name,
      });
      return true;
    } catch (error) {
      this.handleLayerLoadError(name, error);
      this.markLayerLoadComplete(progress, index);
      this.updateLayerLoadModal(progress, {
        index,
        stage: "Skipped",
        fileName: name,
      });
      return false;
    }
  }

  async addParsedLayerSource(
    parseResult,
    {
      title = "Loading files",
      progress,
    },
  ) {
    const index = parseResult.index ?? 0;
    const name = parseResult.name;

    if (!parseResult.ok) {
      this.markLayerLoadComplete(progress, index);
      this.updateLayerLoadModal(progress, {
        index,
        title,
        stage: "Skipped",
        fileName: name,
      });
      return null;
    }

    if (this.wasmMemoryExhausted) {
      this.markLayerLoadComplete(progress, index);
      this.updateLayerLoadModal(progress, {
        index,
        title,
        stage: "Skipped",
        fileName: name,
      });
      parseResult.parsedLayer = null;
      parseResult.interactionPayload = null;
      parseResult.sourceContent = null;
      return null;
    }

    try {
      this.updateLayerLoadModal(progress, {
        index,
        title,
        stage: "Rendering",
        fileName: name,
      });
      await this.waitForPaintBeforeAddingLayer(parseResult.parsedLayer);

      const layerRecord = isDrillSource(parseResult)
        ? await this.createDrillLayerRecord(name, parseResult.sourceContent, {
            offset: parseResult.offset,
            parsedDrill: parseResult.parsedLayer,
          })
        : await this.createParsedLayerRecord(
            name,
            parseResult.parsedLayer,
            {
              offset: parseResult.offset,
              sourceContent: parseResult.sourceContent,
              interactionPayload: parseResult.interactionPayload,
            },
          );
      layerRecord.interactionPayload = parseResult.interactionPayload ?? null;
      this.markLayerLoadComplete(progress, index);
      this.updateLayerLoadModal(progress, {
        index,
        stage: "Loaded",
        fileName: name,
      });
      return layerRecord;
    } catch (error) {
      this.markLayerLoadComplete(progress, index);
      this.handleLayerLoadError(name, error);
      this.updateLayerLoadModal(progress, {
        index,
        stage: "Skipped",
        fileName: name,
      });
      return null;
    } finally {
      parseResult.parsedLayer = null;
      parseResult.interactionPayload = null;
      parseResult.sourceContent = null;
    }
  }

  async buildInteractionLayersForRecords(
    layerRecords,
    { title = "Loading files" } = {},
  ) {
    if (!this.interactionsEnabled || !this.featurePickingAvailable) {
      this.clearInteractionPayloads(layerRecords);
      return;
    }

    const candidates = layerRecords.filter(
      (layer) =>
        layer &&
        layer.interactionPayload &&
        hasRendererLayerId(layer.layerId),
    );
    if (candidates.length === 0) {
      this.clearInteractionPayloads(layerRecords);
      return;
    }

    let processor = this.wasmProcessor;
    const processorIsCurrent = () =>
      processor === this.wasmProcessor &&
      !this.pendingFatalWasmRecovery &&
      !this.isRecoveringWasmProcessor &&
      !this.isWebGlContextLost &&
      !this.isRestoringWebGlContext;
    if (!processorIsCurrent()) {
      this.clearInteractionPayloads(layerRecords);
      return;
    }
    try {
      if (typeof processor?.add_interaction_payload !== "function") {
        throw new Error("Feature picking requires an updated WASM module");
      }
      this.configureWasmProcessorOptions(processor, {
        interactionsEnabled: true,
      });

      this.featurePickingAvailable = false;
      this.clearSelectedFeature({ refresh: false });
      for (const [index, layer] of candidates.entries()) {
        this.updateLoadingModal({
          title,
          stage: "Building picking index",
          fileName: layer.name,
          current: index,
          total: candidates.length,
        });
        await waitForPaint();
        if (!processorIsCurrent()) return;
        this.ensureInteractionMemoryHeadroom();
        if (!processorIsCurrent()) return;
        this.reservePickingIndexMemory(layer.interactionPayload);
        processor.add_interaction_payload(layer.layerId, layer.interactionPayload);
        // The main instance has its own copy now; holding the JS payload
        // until every layer is indexed would only raise the peak.
        layer.interactionPayload = null;
      }

      this.featurePickingAvailable = true;
      this.updateLoadingModal({
        title,
        stage: "Picking ready",
        current: candidates.length,
        total: candidates.length,
      });
    } catch (error) {
      const message = getErrorMessage(error);
      console.error("[Interaction] Failed to build picking index:", error);
      const abandon = isFatalWasmRuntimeError(error);
      this.disableFeaturePickingForCurrentDocument(
        "Feature picking failed",
        `Picking data could not be built; feature picking is disabled for this document: ${message}`,
        { abandon },
      );
      if (this.isWasm32MemoryLimitFailure(error)) {
        this.showMemoryLimitNotice("Feature picking for these layers");
      }
      if (abandon) {
        await this.recoverWasmProcessorAfterFatalError("feature picking", error);
      } else if (typeof processor?.clear_interaction_layers === "function") {
        try {
          processor.clear_interaction_layers();
        } catch (clearError) {
          console.warn("[Interaction] Failed to clear partial picking index:", clearError);
        }
      }
    } finally {
      this.clearInteractionPayloads(layerRecords);
      this.updateUiState();
    }
  }

  /**
   * Grows the main instance once for the picking index about to be built.
   * The index is made of many small allocations, each of which would
   * otherwise grow the memory by a page or two, and those grows cost more
   * than the build itself, several times more on memory64.
   */
  reservePickingIndexMemory(interactionPayload) {
    if (typeof this.wasmModule?.reserve_input_capacity !== "function") {
      return;
    }

    const reserveBytes = getPickingIndexReserveBytes({
      addressBits: this.wasmAddressBits,
      payloadBytes: getTypedArrayBytes(interactionPayload),
      memoryBytes: this.getWasmLinearMemoryBytes(),
    });
    if (reserveBytes === 0) {
      return;
    }
    try {
      this.wasmModule.reserve_input_capacity(reserveBytes);
    } catch (_error) {
      // Building the index reports a real shortage of memory.
    }
  }

  clearInteractionPayloads(layerRecords) {
    for (const layer of layerRecords) {
      if (layer) {
        layer.interactionPayload = null;
      }
    }
  }

  handleLayerLoadError(name, error) {
    const message = getErrorMessage(error);
    if (isNoGeometryError(message)) {
      console.warn(`Skipped file ${name}:`, error);
      this.addDiagnostic("warning", name, message);
      return;
    }

    console.error(`Failed to load file ${name}:`, error);
    this.addDiagnostic("error", name, message);
    if (this.isWasm32MemoryLimitFailure(error)) {
      this.showMemoryLimitNotice(name);
      return;
    }
    this.showError(`Failed to load file ${name}: ${message}`);
  }

  /**
   * Whether a failure means the data needs more than the 4 GiB a wasm32
   * instance can address, on a page whose main instance runs wasm32. Worker
   * failures carry the worker's trap state and memory size; anything else
   * happened on the main instance.
   */
  isWasm32MemoryLimitFailure(error) {
    if (!this.wasm32Reason) {
      return false;
    }
    const failure = error?.wasmFailure;
    return exceedsWasm32Memory({
      message: getErrorMessage(error),
      trapped: failure
        ? failure.trapped
        : typeof WebAssembly !== "undefined" &&
          error instanceof WebAssembly.RuntimeError,
      memoryBytes: failure ? failure.memoryBytes : this.getWasmLinearMemoryBytes(),
    });
  }

  /**
   * Tells the user that `subject` needs more than 4 GiB and what would let
   * the viewer load it: a browser with memory64, dropping `?wasm=32`, or a
   * reload when the memory64 build failed to load.
   */
  showMemoryLimitNotice(subject) {
    const advice = this.getMemory64BrowserAdvice();
    const notice =
      this.wasm32Reason === WASM32_REASON_PINNED
        ? {
            title: "More than 4 GiB needed",
            lead: `${subject} needs more than 4\u00a0GiB of memory, but ?wasm=32 in the address keeps the viewer on the wasm32 build. Remove it to use memory64.`,
          }
        : this.wasm32Reason === WASM32_REASON_UNAVAILABLE
          ? {
              title: "More than 4 GiB needed",
              lead: `${subject} needs more than 4\u00a0GiB of memory, but the memory64 build could not be loaded. Reload the page to try again.`,
            }
          : {
              title: "Unsupported browser",
              lead: `${subject} needs more than the 4\u00a0GiB of memory this browser gives WebAssembly. ${advice.lead}`,
              items: advice.items,
              note: advice.note,
            };
    this.notifications.showMemoryLimitNotice({
      ...notice,
      duration: MEMORY_LIMIT_NOTICE_DURATION_MS,
    });
  }

  /**
   * Where to open data that needs memory64. On iPhone and iPad every browser
   * runs Safari's engine, so only a computer will do there.
   */
  getMemory64BrowserAdvice() {
    const items = MEMORY64_BROWSERS.map(
      ({ name, version }) => `${name} ${version} or later`,
    );
    return isAppleMobileDevice()
      ? {
          lead: "Open it on a computer, in a browser that supports WebAssembly memory64:",
          items,
          note: "On iPhone and iPad every browser uses Safari's engine, which does not support it yet.",
        }
      : {
          lead: "Open the viewer in a browser that supports WebAssembly memory64:",
          items,
          note: "Safari does not support it yet.",
        };
  }

  /**
   * Explains a load the browser ended the page in the middle of. No error
   * reached the page then, so the cause is inferred: memory, the usual reason
   * a browser kills a tab, and on a wasm32-only browser the missing memory64.
   */
  showInterruptedLoadNotice(load, { skippedUrl = false } = {}) {
    const stopped = `Loading ${describeLoadedFiles(load)} stopped this page before it finished`;
    const retry = skippedUrl
      ? " It was not loaded again; reload the page to try once more."
      : "";
    let notice;
    if (this.wasm32Reason === WASM32_REASON_UNSUPPORTED) {
      const advice = this.getMemory64BrowserAdvice();
      notice = {
        title: "Unsupported browser",
        lead: `${stopped}, most likely because it needs more memory than this browser gives WebAssembly. ${advice.lead}`,
        items: advice.items,
        note: `${advice.note}${retry}`,
      };
    } else if (this.wasm32Reason === WASM32_REASON_PINNED) {
      notice = {
        title: "Loading stopped",
        lead: `${stopped}, most likely for lack of memory. ?wasm=32 in the address keeps the viewer on the 4\u00a0GiB wasm32 build; remove it to use memory64.${retry}`,
      };
    } else {
      notice = {
        title: "Loading stopped",
        lead: `${stopped}, most likely because the device ran out of memory.${retry}`,
      };
    }
    this.notifications.showMemoryLimitNotice({
      ...notice,
      duration: MEMORY_LIMIT_NOTICE_DURATION_MS,
    });
  }

  reserveWasmInputCapacity(content) {
    if (typeof this.wasmModule?.reserve_input_capacity !== "function") {
      return;
    }

    const byteLength = getUtf8ByteLength(content);
    const reserveBytes = byteLength + WASM_INPUT_RESERVE_MARGIN_BYTES;

    try {
      this.wasmModule.reserve_input_capacity(reserveBytes);
    } catch (error) {
      throw new Error(getErrorMessage(error));
    }
  }

  getWasmLinearMemoryBytes() {
    const byteLength = Number(this.wasmExports?.memory?.buffer?.byteLength);
    return Number.isFinite(byteLength) && byteLength > 0 ? byteLength : null;
  }

  hasWasmLinearMemoryHeadroom(limitBytes) {
    const currentBytes = this.getWasmLinearMemoryBytes();
    if (!Number.isFinite(currentBytes)) {
      return true;
    }
    return currentBytes < limitBytes;
  }

  /**
   * Size the main instance's linear memory may reach before the viewer stops
   * adding layers and picking data: just under 4 GiB on wasm32, and up to
   * just under 16 GiB on a memory64 main instance.
   */
  getWasmLinearMemoryLimitBytes() {
    return getLinearMemoryLimitBytes(this.wasmAddressBits);
  }

  ensureRenderPayloadMemoryHeadroom() {
    if (this.hasWasmLinearMemoryHeadroom(this.getWasmLinearMemoryLimitBytes())) {
      return;
    }

    this.wasmMemoryExhausted = true;
    throw new Error("WASM memory limit reached");
  }

  ensureInteractionMemoryHeadroom() {
    if (this.hasWasmLinearMemoryHeadroom(this.getWasmLinearMemoryLimitBytes())) {
      return;
    }
    throw new Error("WASM memory limit reached");
  }

  createLayerRecoverySnapshot(layer) {
    const snapshot = {
      id: layer.id,
      layerId: layer.layerId,
      kind: layer.kind ?? GERBER_LAYER_KIND,
      name: layer.name,
      visible: layer.visible,
      color: layer.color ? [...layer.color] : null,
      alpha: normalizeOptionalLayerAlpha(layer.alpha),
      inverted: Boolean(layer.inverted),
      invertedLayerId: layer.invertedLayerId ?? null,
      invertedOutlineLayerId: layer.invertedOutlineLayerId ?? null,
      invertedErrorKey: layer.invertedErrorKey ?? null,
      invertedSourceKey: layer.invertedSourceKey ?? null,
      sourceContent: layer.sourceContent,
      sourceName: layer.sourceName,
      offset: { ...normalizeLayerOffset(layer.offset) },
      bounds: layer.bounds ? { ...layer.bounds } : null,
      renderBounds: layer.renderBounds ? { ...layer.renderBounds } : null,
    };
    if (isDrillLayer(layer)) {
      snapshot.outlineLayerId = layer.outlineLayerId;
      snapshot.fillLayerId = layer.fillLayerId;
      snapshot.drillMetadata = layer.drillMetadata;
      snapshot.drillType = layer.drillType;
      snapshot.rawBounds = layer.rawBounds ? { ...layer.rawBounds } : null;
    } else if (isCompositeLayer(layer)) {
      snapshot.sourceIds = [...layer.sourceIds];
      snapshot.slotSourceIds = [...layer.slotSourceIds];
      snapshot.visibleBitset = layer.visibleBitset.slice();
      snapshot.error = layer.error ?? null;
    }
    return snapshot;
  }

  async restoreLayerFromSnapshot(
    layer,
    {
      processor = this.wasmProcessor,
      ownsRestore = () => true,
    } = {},
  ) {
    if (!ownsRestore() || processor !== this.wasmProcessor) return false;
    if (layer.kind === COMPOSITE_LAYER_KIND) {
      const restored = {
        ...layer,
        layerId: null,
        rendererDefinitionKey: null,
        sourceIds: [...layer.sourceIds],
        slotSourceIds: [...layer.slotSourceIds],
        visibleBitset: new Uint8Array(layer.visibleBitset),
      };
      if (!ownsRestore() || processor !== this.wasmProcessor) return false;
      this.prepareLayerMetadata(restored);
      this.layers.push(restored);
      return true;
    }
    const options = {
      id: layer.id,
      visible: layer.visible,
      color: layer.color,
      alpha: layer.alpha,
      inverted: layer.inverted,
      sourceContent: layer.sourceContent,
      sourceName: layer.sourceName,
      offset: layer.offset,
      drillType: layer.drillType,
      skipFatalRecovery: true,
    };

    const restored = layer.kind === DRILL_LAYER_KIND
      ? await this.createDrillLayerRecord(
          layer.name,
          layer.sourceContent,
          options,
          processor,
        )
      : await this.createGerberLayerRecord(
          layer.name,
          layer.sourceContent,
          options,
          processor,
        );
    if (!ownsRestore() || processor !== this.wasmProcessor) {
      return false;
    }
    this.commitLayerMetadata(restored);
    return true;
  }

  preparePendingLayerRecordsForRecovery() {
    for (const layer of this.pendingLayerRecordsForRecovery ?? []) {
      if (layer && typeof layer.sourceContent === "string") {
        this.prepareLayerMetadata(layer);
      }
    }
  }

  snapshotLayersForRecovery() {
    this.preparePendingLayerRecordsForRecovery();
    const committedSnapshots = this.layers.map((layer) =>
      this.createLayerRecoverySnapshot(layer),
    );
    const committedIds = new Set(this.layers.map((layer) => layer.id));
    const pendingSnapshots = (this.pendingLayerRecordsForRecovery ?? [])
      .filter(
        (layer) =>
          layer &&
          !committedIds.has(layer.id) &&
          typeof layer.sourceContent === "string",
      )
      .map((layer) => this.createLayerRecoverySnapshot(layer));

    return [...committedSnapshots, ...pendingSnapshots];
  }

  collectPendingLayerRecoveryIds() {
    this.preparePendingLayerRecordsForRecovery();
    return new Set(
      (this.pendingLayerRecordsForRecovery ?? [])
        .filter((layer) => layer && typeof layer.sourceContent === "string")
        .map((layer) => layer.id),
    );
  }

  clearRecoveredPendingLayerRecords(recoveredLayerIds) {
    if (!this.pendingLayerRecordsForRecovery || recoveredLayerIds.size === 0) {
      return;
    }

    for (
      let index = 0;
      index < this.pendingLayerRecordsForRecovery.length;
      index++
    ) {
      const layer = this.pendingLayerRecordsForRecovery[index];
      if (layer && recoveredLayerIds.has(layer.id)) {
        this.pendingLayerRecordsForRecovery[index] = null;
      }
    }
  }

  disposeWasmProcessor({ abandon = false } = {}) {
    if (!this.wasmProcessor) return;

    const processor = this.wasmProcessor;
    this.wasmProcessor = null;
    this.disposeWasmProcessorInstance(processor, "processor", { abandon });
  }

  disposeInteractionProcessor({ abandon = false } = {}) {
    if (!this.interactionProcessor) return;

    const processor = this.interactionProcessor;
    this.interactionProcessor = null;
    this.disposeWasmProcessorInstance(processor, "interaction processor", {
      abandon,
    });
  }

  getFeaturePickingProcessorForGerber() {
    if (!this.interactionsEnabled || !this.featurePickingAvailable) {
      return null;
    }
    return this.interactionProcessor ?? this.wasmProcessor;
  }

  getFeaturePickingProcessorForLayer(layer) {
    if (!this.interactionsEnabled || !this.featurePickingAvailable) {
      return null;
    }
    return isDrillLayer(layer)
      ? this.wasmProcessor
      : this.getFeaturePickingProcessorForGerber();
  }

  disableFeaturePickingForCurrentDocument(
    title,
    detail,
    { abandon = false } = {},
  ) {
    this.featurePickingAvailable = false;
    this.disposeInteractionProcessor({ abandon });
    this.clearSelectedFeature({ refresh: false });
    this.addDiagnostic("error", title, detail);
    this.showError(`${title}: ${detail}`);
    this.updateUiState();
    this.requestRender();
  }

  disposeWasmProcessorInstance(processor, label = "processor", { abandon = false } = {}) {
    if (!processor) return;
    if (abandon) {
      try {
        processor.__destroy_into_raw?.();
      } catch (error) {
        console.warn(`[WASM] Failed to abandon ${label}:`, error);
      }
      return;
    }
    if (typeof processor.free === "function") {
      try {
        processor.free();
      } catch (error) {
        console.warn(`[WASM] Failed to dispose ${label}:`, error);
      }
    }
  }

  async waitForWasmProcessorRecovery() {
    while (this.pendingFatalWasmRecovery || this.isRecoveringWasmProcessor) {
      if (this.wasmRecoveryPromise) {
        await this.wasmRecoveryPromise;
      } else {
        // Fatal recovery is scheduled in a microtask. Yield until it publishes
        // the recovery promise instead of letting another queued layer mutate
        // the processor that is about to be abandoned.
        await Promise.resolve();
      }
    }
  }

  async recoverWasmProcessorAfterFatalError(failedLayerName, error) {
    if (this.isRecoveringWasmProcessor) {
      await this.waitForWasmProcessorRecovery();
      return;
    }
    if (this.isWebGlContextLost) {
      return;
    }
    this.invalidateRendererInteractionState();
    this.compositeLayerDialog.finish(null);
    this.renameLayerDialog.finish(null);
    if (this.compositeSelection) {
      // A trapped processor cannot safely accept the rollback upload. The
      // authoritative layer bitset is still the pre-selection value because
      // edits live only in the draft until Done.
      this.finishCompositeSelection(false, { skipRenderer: true });
    }

    const recoveredPendingLayerIds = this.collectPendingLayerRecoveryIds();
    const layerSnapshot = this.snapshotLayersForRecovery();
    if (layerSnapshot.length === 0) {
      this.disposeWasmProcessor({ abandon: true });
      this.disposeInteractionProcessor({ abandon: true });
      this.featurePickingAvailable = false;
      this.createWebGlProcessor();
      this.disableProcessorInteractions(this.wasmProcessor);
      this.clearSelectedFeature({ refresh: false });
      this.clearRecoveredPendingLayerRecords(recoveredPendingLayerIds);
      return;
    }

    const viewState = this.captureCanvasViewState();
    const nextLayerDomId = this.nextLayerDomId;
    const nextColorIndex = this.nextColorIndex;
    let finishRecovery = null;

    this.wasmRecoveryPromise = new Promise((resolve) => {
      finishRecovery = resolve;
    });
    this.activeWasmRecoveryState = {
      layerSnapshot,
      viewState,
      nextLayerDomId,
      nextColorIndex,
    };
    this.isRecoveringWasmProcessor = true;
    this.cancelPendingRenderFrame();
    this.cancelLazyViewportRender();
    this.renderLayerList();
    this.updateUiState();
    this.addDiagnostic(
      "warning",
      "Renderer recovered",
      `Rebuilding layers after ${failedLayerName} left renderer state unusable: ${getErrorMessage(error)}`,
    );

    try {
      this.disposeWasmProcessor({ abandon: true });
      this.disposeInteractionProcessor({ abandon: true });
      this.featurePickingAvailable = false;
      this.layers = [];
      this.clearSelectedFeature({ refresh: false });
      this.createWebGlProcessor();
      this.disableProcessorInteractions(this.wasmProcessor);
      this.resizeCanvas({ allowProcessorResize: true, preserveViewState: viewState });

      let restoreCausedFatalError = false;
      for (const layer of layerSnapshot) {
        try {
          await this.restoreLayerFromSnapshot(layer);
          if (this.isWebGlContextLost) break;
        } catch (restoreError) {
          const message = getErrorMessage(restoreError);
          console.error(`[WASM] Failed to restore layer ${layer.name}:`, restoreError);
          this.addDiagnostic("error", `Restore failed: ${layer.name}`, message);
          if (isFatalWasmRuntimeError(restoreError)) {
            restoreCausedFatalError = true;
            break;
          }
          if (this.isWebGlContextLost) break;
        }
      }

      if (restoreCausedFatalError && !this.isWebGlContextLost) {
        // The new processor also OOM'd during restore; create a fresh empty one
        // so subsequent callers don't encounter a trapped WASM module.
        this.layers = [];
        this.disposeWasmProcessor({ abandon: true });
        this.createWebGlProcessor();
        this.disableProcessorInteractions(this.wasmProcessor);
        this.resizeCanvas({ allowProcessorResize: true, preserveViewState: viewState });
      }

      this.nextLayerDomId = nextLayerDomId;
      this.nextColorIndex = nextColorIndex;
      this.restoreCanvasViewState(viewState);
      this.renderLayerList();
    } finally {
      this.clearRecoveredPendingLayerRecords(recoveredPendingLayerIds);
      this.isRecoveringWasmProcessor = false;
      if (!this.isWebGlContextLost && !this.isRestoringWebGlContext) {
        this.activeWasmRecoveryState = null;
      }
      finishRecovery?.();
      this.wasmRecoveryPromise = null;
      this.renderLayerList();
      this.updateUiState();
      this.requestRender();
    }
  }

  showFileSizeWarning(oversizedFiles) {
    this.notifications.showFileSizeWarning(oversizedFiles);
  }

  showError(message) {
    this.notifications.showError(message);
  }

  showNotification(title, variant, duration, renderMessage) {
    this.notifications.show(title, variant, renderMessage, duration);
  }

  hideNotification() {
    this.notifications.hide();
  }

  createLayerMetadata(
    name,
    layerId,
    options = {},
    processor = this.wasmProcessor,
  ) {
    if (layerId === undefined || layerId === null) {
      throw new Error("Failed to get layer ID from WASM processor");
    }
    if (!processor) {
      throw new Error("WebGL renderer is not available");
    }

    const bounds = processor.get_layer_boundary(layerId);
    return {
      id: options.id ?? null,
      layerId: layerId,
      kind: options.kind ?? GERBER_LAYER_KIND,
      name: name,
      visible: options.visible ?? true,
      color: options.color ? [...options.color] : null,
      alpha: normalizeOptionalLayerAlpha(options.alpha),
      inverted: options.inverted ?? false,
      invertedLayerId: options.invertedLayerId ?? null,
      invertedOutlineLayerId: options.invertedOutlineLayerId ?? null,
      invertedErrorKey: null,
      invertedSourceKey: null,
      sourceName: options.sourceName ?? name,
      sourceContent: options.sourceContent,
      offset: normalizeLayerOffset(options.offset),
      renderBounds: options.renderBounds ?? null,
      bounds: {
        minX: bounds.min_x,
        maxX: bounds.max_x,
        minY: bounds.min_y,
        maxY: bounds.max_y,
      },
    };
  }

  commitLayerMetadata(
    layer,
    { updateUiState = true, invalidateCompositeBounds = true } = {},
  ) {
    const previousAutoOutlineId = this.findAutomaticBoardOutlineLayer()?.id ?? null;
    this.prepareLayerMetadata(layer);
    this.layers.push(layer);
    if (
      invalidateCompositeBounds &&
      isGerberLayer(layer) &&
      !this.invalidateCompositeDefinitionsForGerberSetChange(previousAutoOutlineId)
    ) {
      return layer;
    }
    if (updateUiState) {
      this.updateUiState();
    }
    return layer;
  }

  prepareLayerMetadata(layer) {
    if (!layer.id) {
      layer.id = `layer-${this.nextLayerDomId++}`;
    }
    if (isDrillLayer(layer)) {
      layer.drillType = layer.drillType ?? getDrillType(layer.name);
      layer.color = layer.color
        ? [...layer.color]
        : getDefaultDrillColor(layer.name);
      return layer;
    }
    if (layer.color) {
      layer.color = [...layer.color];
    } else {
      layer.color = [
        ...this.colorPalette[this.nextColorIndex % this.colorPalette.length],
      ];
      this.nextColorIndex++;
    }
    layer.alpha = normalizeOptionalLayerAlpha(layer.alpha);
    return layer;
  }

  addLayerMetadata(name, layerId, options = {}) {
    const layer = this.createLayerMetadata(name, layerId, options);
    return this.commitLayerMetadata(layer);
  }

  async addLayer(name, content, options = {}) {
    const layer = await this.createGerberLayerRecord(name, content, options);
    return this.commitLayerMetadata(layer);
  }

  async createGerberLayerRecord(
    name,
    content,
    options = {},
    processor = undefined,
  ) {
    try {
      const useCurrentProcessor = processor === undefined;
      if (!options.skipFatalRecovery) {
        await this.waitForWasmProcessorRecovery();
        // Multiple parsed layers can resume from their initial wait in the
        // same microtask checkpoint. A preceding layer may start recovery
        // before this continuation runs, so re-check ownership here.
        while (this.pendingFatalWasmRecovery || this.isRecoveringWasmProcessor) {
          await this.waitForWasmProcessorRecovery();
        }
        if (this.wasmMemoryExhausted) {
          throw new Error("WASM memory limit reached");
        }
      }
      if (useCurrentProcessor) processor = this.wasmProcessor;
      if (!processor || this.isWebGlContextLost) {
        throw new Error("WebGL renderer is not available");
      }

      // add layer to WASM processor and get layer ID
      this.ensureParserOptionsSupported({}, processor);
      this.reserveWasmInputCapacity(content);
      const offset = normalizeLayerOffset(options.offset);
      if (
        hasLayerOffset(offset) &&
        typeof processor.add_layer_with_offset !== "function"
      ) {
        throw new Error("Layer offset requires an updated WASM module");
      }
      const layerId = hasLayerOffset(offset)
        ? processor.add_layer_with_offset(content, offset.x, offset.y)
        : processor.add_layer(content);
      return this.createLayerMetadata(name, layerId, {
        ...options,
        sourceContent: options.sourceContent ?? content,
        offset,
      }, processor);
    } catch (error) {
      if (isNoGeometryError(getErrorMessage(error))) {
        console.warn(`[Layer] Skipped layer ${name}:`, error);
        throw error;
      }

      if (isFatalWasmRuntimeError(error) && !options.skipFatalRecovery) {
        await this.recoverWasmProcessorAfterFatalError(name, error);
        this.wasmMemoryExhausted = true;
      }

      console.error(`[Layer] Failed to add layer ${name}:`, error);
      throw error;
    }
  }

  async addDrillLayer(name, content, options = {}) {
    const layer = await this.createDrillLayerRecord(name, content, options);
    this.reportOdbDiagnostics(name, this.takeOdbDiagnostics());
    return this.commitLayerMetadata(layer);
  }

  async createDrillLayerRecord(
    name,
    content,
    options = {},
    processor = undefined,
  ) {
    try {
      const useCurrentProcessor = processor === undefined;
      if (!options.skipFatalRecovery) {
        await this.waitForWasmProcessorRecovery();
        while (this.pendingFatalWasmRecovery || this.isRecoveringWasmProcessor) {
          await this.waitForWasmProcessorRecovery();
        }
        if (this.wasmMemoryExhausted) {
          throw new Error("WASM memory limit reached");
        }
      }
      if (useCurrentProcessor) processor = this.wasmProcessor;
      if (!processor || this.isWebGlContextLost) {
        throw new Error("WebGL renderer is not available");
      }
      if (typeof processor.add_drill_layer !== "function") {
        throw new Error("Drill rendering requires an updated WASM module");
      }

      if (options.parsedDrill) this.ensureRenderPayloadMemoryHeadroom();
      else this.reserveWasmInputCapacity(content);
      const offset = normalizeLayerOffset(options.offset);
      let result;
      if (options.parsedDrill) {
        if (typeof processor.add_drill_render_payload !== "function") {
          throw new Error("Parallel drill rendering requires an updated WASM module");
        }
        result = processor.add_drill_render_payload(options.parsedDrill);
        result.metadata = options.parsedDrill.metadata;
      } else if (offset.x !== 0 || offset.y !== 0) {
        if (typeof processor.add_drill_layer_with_offset !== "function") {
          throw new Error("Drill layer offsets require an updated WASM module");
        }
        result = processor.add_drill_layer_with_offset(content, offset.x, offset.y);
      } else {
        result = processor.add_drill_layer(content);
      }
      const outlineLayerId = Number(result?.outlineLayerId);
      const fillLayerId = Number(result?.fillLayerId);
      if (!Number.isFinite(outlineLayerId) || !Number.isFinite(fillLayerId)) {
        throw new Error("Failed to get drill layer IDs from WASM processor");
      }

      const bounds = processor.get_layer_boundary(outlineLayerId);
      const drillType = options.drillType ?? getDrillType(name);
      const outlineStyle = this.getDrillOutlineStyle({ drillType });
      const rawBounds = {
        minX: bounds.min_x,
        maxX: bounds.max_x,
        minY: bounds.min_y,
        maxY: bounds.max_y,
      };
      const layer = {
        id: options.id ?? null,
        kind: DRILL_LAYER_KIND,
        name,
        drillType,
        visible: options.visible ?? true,
        color: options.color ? [...options.color] : getDefaultDrillColor(name),
        layerId: outlineLayerId,
        outlineLayerId,
        fillLayerId,
        drillMetadata: normalizeDrillMetadata(result?.metadata),
        sourceName: options.sourceName ?? name,
        sourceContent: options.sourceContent ?? content,
        offset,
        rawBounds,
        bounds: expandBounds(rawBounds, outlineStyle.worldMm),
      };
      this.applyDrillLayerOutlineStyle(layer, processor);
      return layer;
    } catch (error) {
      if (isFatalWasmRuntimeError(error) && !options.skipFatalRecovery) {
        await this.recoverWasmProcessorAfterFatalError(name, error);
        this.wasmMemoryExhausted = true;
      }

      console.error(`[Layer] Failed to add drill layer ${name}:`, error);
      throw error;
    }
  }

  async addParsedLayer(name, parsedLayer, options = {}) {
    if (typeof options.sourceContent !== "string") {
      throw new Error(
        "addParsedLayer requires options.sourceContent for renderer recovery",
      );
    }

    const layer = await this.createParsedLayerRecord(name, parsedLayer, options);
    return this.commitLayerMetadata(layer);
  }

  async createParsedLayerRecord(
    name,
    parsedLayer,
    options = {},
    processor = undefined,
  ) {
    try {
      const useCurrentProcessor = processor === undefined;
      if (!options.skipFatalRecovery) {
        await this.waitForWasmProcessorRecovery();
        while (this.pendingFatalWasmRecovery || this.isRecoveringWasmProcessor) {
          await this.waitForWasmProcessorRecovery();
        }
        if (this.wasmMemoryExhausted) {
          throw new Error("WASM memory limit reached");
        }
      }
      if (useCurrentProcessor) processor = this.wasmProcessor;
      if (!processor || this.isWebGlContextLost) {
        throw new Error("WebGL renderer is not available");
      }

      let layerId;
      this.ensureRenderPayloadMemoryHeadroom();
      if (typeof processor.add_render_payload === "function") {
        layerId = processor.add_render_payload(parsedLayer);
      } else if (typeof processor.add_parsed_layer === "function") {
        layerId = processor.add_parsed_layer(parsedLayer);
      } else {
        throw new Error("Parsed layer rendering requires an updated WASM module");
      }
      return this.createLayerMetadata(name, layerId, options, processor);
    } catch (error) {
      if (isNoGeometryError(getErrorMessage(error))) {
        console.warn(`[Layer] Skipped layer ${name}:`, error);
        throw error;
      }

      if (isFatalWasmRuntimeError(error) && !options.skipFatalRecovery) {
        await this.recoverWasmProcessorAfterFatalError(name, error);
        this.wasmMemoryExhausted = true;
      }

      console.error(`[Layer] Failed to add parsed layer ${name}:`, error);
      throw error;
    }
  }

  requestRender() {
    this.cancelLazyViewportRender();

    if (this.pendingRenderFrame !== null) {
      return;
    }

    this.pendingRenderFrame = requestAnimationFrame(() => {
      this.pendingRenderFrame = null;
      this.render();
    });
  }

  scheduleLazyViewportRender(delayMs = LAZY_WHEEL_RENDER_DELAY_MS) {
    if (this.pendingLazyRenderTimer !== null) {
      clearTimeout(this.pendingLazyRenderTimer);
    }

    this.pendingLazyRenderTimer = window.setTimeout(() => {
      this.pendingLazyRenderTimer = null;
      this.lazyViewportRenderState = null;
      this.clearViewportCssTransform();
      this.syncRenderingModeControls();
      this.requestRender();
    }, delayMs);
    this.syncRenderingModeControls();
  }

  flushLazyViewportRender() {
    const hadPendingRender = this.pendingLazyRenderTimer !== null;
    const hadViewportTransform = this.isViewportTransformActive;
    this.cancelLazyViewportRender();
    if (hadPendingRender || hadViewportTransform) {
      this.requestRender();
    }
  }

  cancelLazyViewportRender() {
    const hadLazyViewportState =
      this.pendingLazyRenderTimer !== null ||
      this.lazyViewportRenderState !== null ||
      this.isViewportTransformActive;
    if (this.pendingLazyRenderTimer !== null) {
      clearTimeout(this.pendingLazyRenderTimer);
      this.pendingLazyRenderTimer = null;
    }
    this.lazyViewportRenderState = null;
    this.clearViewportCssTransform();
    if (hadLazyViewportState) {
      this.syncRenderingModeControls();
    }
  }

  cancelPendingRenderFrame() {
    if (this.pendingRenderFrame === null) {
      return;
    }
    cancelAnimationFrame(this.pendingRenderFrame);
    this.pendingRenderFrame = null;
  }

  flushPendingRenderFrame() {
    if (this.pendingRenderFrame === null) {
      return;
    }
    this.cancelPendingRenderFrame();
    this.render();
  }

  isLazyViewportPreviewActive() {
    return (
      this.pendingLazyRenderTimer !== null ||
      this.lazyViewportRenderState !== null
    );
  }

  applyViewportCssTransform(transform, origin = "50% 50%") {
    this.isViewportTransformActive = true;
    this.canvas.style.transformOrigin = origin;
    this.canvas.style.transform = transform;
  }

  clearViewportCssTransform() {
    if (!this.isViewportTransformActive) {
      return;
    }
    this.isViewportTransformActive = false;
    this.canvas.style.transform = "";
    this.canvas.style.transformOrigin = "";
  }

  render() {
    if (
      !this.wasmProcessor ||
      this.isWebGlContextLost ||
      this.isRestoringWebGlContext ||
      this.isRecoveringWasmProcessor ||
      this.pendingFatalWasmRecovery
    ) {
      this.renderMeasurements();
      return;
    }

    try {
      if (this.compositeSelection) {
        const previewRendered = this.renderCompositeSelectionPreview();
        if (previewRendered && this.compositeSelection) {
          this.compositeSelection.lastPixelKey = null;
        }
        this.zoomReadout.textContent = this.formatZoom();
        this.boundsReadout.textContent = this.formatCombinedBounds();
        this.renderMeasurements();
        return;
      }
      const payload = this.getRenderLayerPayload();
      if (!payload) {
        this.renderMeasurements();
        return;
      }
      const { activeLayerIds, colorData, blendModes, alpha } = payload;

      // Render with active layers
      if (blendModes.some((mode) => mode !== 0)) {
        if (typeof this.wasmProcessor.render_with_clear_and_blend_modes !== "function") {
          throw new Error("Stack compositing and drill rendering require an updated WASM module");
        }
        this.wasmProcessor.render_with_clear_and_blend_modes(
          activeLayerIds,
          colorData,
          blendModes,
          this.getViewScaleX(),
          this.getViewScaleY(),
          this.camera.offsetX,
          this.camera.offsetY,
          alpha,
          true,
        );
      } else {
        this.wasmProcessor.render(
          activeLayerIds,
          colorData,
          this.getViewScaleX(),
          this.getViewScaleY(),
          this.camera.offsetX,
          this.camera.offsetY,
          alpha,
        );
      }
      this.syncCompositeRenderErrors();
      this.renderSelectedFeatureHighlight();
      this.zoomReadout.textContent = this.formatZoom();
      this.boundsReadout.textContent = this.formatCombinedBounds();
    } catch (error) {
      if (!this.scheduleCompositeFatalRecovery(null, error, "rendering")) {
        const message = getErrorMessage(error);
        console.error("[Render] Failed to render:", error);
        this.addDiagnostic("error", "Render failed", message);
      }
    }

    this.renderMeasurements();
  }

  syncCompositeRenderErrors() {
    if (typeof this.wasmProcessor?.get_composite_error !== "function") return;
    let layerListChanged = false;
    for (const layer of this.layers) {
      if (!isCompositeLayer(layer) || !hasRendererLayerId(layer.layerId)) {
        continue;
      }
      let nextError = null;
      try {
        nextError = this.wasmProcessor.get_composite_error(layer.layerId) || null;
      } catch (error) {
        if (this.scheduleCompositeFatalRecovery(layer, error, "rendering")) {
          return;
        }
        nextError = getErrorMessage(error);
      }
      if (nextError) {
        if (layer.renderError !== nextError) {
          this.addDiagnostic(
            "error",
            `Composite failed: ${layer.name}`,
            nextError,
          );
          layerListChanged = true;
        }
        layer.renderError = nextError;
        layer.error = nextError;
      } else if (layer.renderError) {
        if (layer.error === layer.renderError) layer.error = null;
        layer.renderError = null;
        layerListChanged = true;
      }
    }
    if (layerListChanged) this.renderLayerList();
  }

  renderSelectedFeatureHighlight() {
    if (!this.selectedFeature) return;

    try {
      if (this.clearSelectedFeatureIfUnavailable()) {
        return;
      }
      if (isCompositeAreaSelection(this.selectedFeature)) {
        if (
          typeof this.wasmProcessor?.render_composite_area_highlight !==
          "function"
        ) {
          this.clearSelectedFeature({ refresh: false });
          return;
        }
        const result = this.wasmProcessor.render_composite_area_highlight(
          this.selectedFeature.layerId,
          this.selectedFeature.coverageCode,
          this.getViewScaleX(),
          this.getViewScaleY(),
          this.camera.offsetX,
          this.camera.offsetY,
        );
        if (result === "highlight_skipped") {
          this.clearSelectedFeature({ refresh: false });
          this.updateUiState();
        }
      } else if (
        typeof this.wasmProcessor?.render_interaction_highlight === "function"
      ) {
        this.wasmProcessor.render_interaction_highlight(
          this.selectedFeature.layerId,
          this.selectedFeature.featureId,
          this.getViewScaleX(),
          this.getViewScaleY(),
          this.camera.offsetX,
          this.camera.offsetY,
        );
      }
    } catch (error) {
      const layer = this.selectedFeature?.layer;
      if (
        isCompositeLayer(layer) &&
        this.scheduleCompositeFatalRecovery(
          layer,
          error,
          `composite area highlight ${layer.name}`,
        )
      ) {
        return;
      }
      const message = getErrorMessage(error);
      console.error("[Render] Failed to render feature highlight:", error);
      this.addDiagnostic("error", "Feature highlight failed", message);
      this.clearSelectedFeature();
    }
  }

  getVisibleGerberBounds({
    excludeLayerId = null,
    selectedLayerIds = null,
    useRenderBounds = false,
  } = {}) {
    let minX = Infinity;
    let maxX = -Infinity;
    let minY = Infinity;
    let maxY = -Infinity;
    let count = 0;

    for (const layer of this.layers) {
      const selectedByDependency = selectedLayerIds?.has(layer.id) ?? false;
      if (
        isDrillLayer(layer) ||
        isCompositeLayer(layer) ||
        (selectedLayerIds ? !selectedByDependency : !layer.visible) ||
        layer.id === excludeLayerId ||
        !(useRenderBounds ? getLayerRenderBounds(layer) : getLayerRawBounds(layer))
      ) {
        continue;
      }

      const bounds = useRenderBounds ? getLayerRenderBounds(layer) : getLayerRawBounds(layer);
      if (
        !Number.isFinite(bounds.minX) ||
        !Number.isFinite(bounds.maxX) ||
        !Number.isFinite(bounds.minY) ||
        !Number.isFinite(bounds.maxY)
      ) {
        continue;
      }

      minX = Math.min(minX, bounds.minX);
      maxX = Math.max(maxX, bounds.maxX);
      minY = Math.min(minY, bounds.minY);
      maxY = Math.max(maxY, bounds.maxY);
      count++;
    }

    if (count === 0 || minX >= maxX || minY >= maxY) {
      return null;
    }

    return { minX, maxX, minY, maxY };
  }

  getLayerDisplayBounds(layer, selectedLayerIds = null) {
    if (isCompositeLayer(layer) || !layer?.inverted || isDrillLayer(layer)) {
      return getLayerRenderBounds(layer);
    }
    const fillSource = this.getInvertedFillSource(layer, selectedLayerIds);
    const targetRenderBounds = getLayerRenderBounds(layer);
    if (
      layer.invertedErrorKey &&
      !this.hasInvertedLayerCache(layer)
    ) {
      return targetRenderBounds;
    }
    if (fillSource?.type === "outline") {
      const targetOffset = normalizeLayerOffset(layer.offset);
      const sourceKey = this.getInvertedLayerSourceKey(layer, fillSource, targetOffset);
      if (
        layer.renderBounds &&
        String(layer.invertedSourceKey ?? "").startsWith(`${sourceKey}|fallback:`)
      ) {
        return (
          this.getInvertedBoundsFillSource(layer, selectedLayerIds)?.bounds ??
          layer.renderBounds
        );
      }
    }
    return fillSource?.bounds ?? targetRenderBounds;
  }

  getViewportFitLayers(selectedLayerIds) {
    return this.layers.map((layer) => {
      const bounds = this.getLayerDisplayBounds(layer, selectedLayerIds);
      if (bounds === getLayerRenderBounds(layer)) {
        return layer;
      }
      return {
        ...layer,
        renderBounds: bounds,
      };
    });
  }

  findAutomaticBoardOutlineLayer(targetLayer = null) {
    return (
      this.layers.find(
        (layer) =>
          layer.id !== targetLayer?.id &&
          typeof layer.sourceContent === "string" &&
          isBoardOutlineLayer(layer),
      ) ?? null
    );
  }

  getCompositeSourceLayers(layer) {
    return layer.slotSourceIds
      .map((sourceId) => this.layers.find((candidate) => candidate.id === sourceId))
      .filter(isGerberLayer);
  }

  getCompositeBoundsFallback(layer) {
    const candidates = [
      ...this.layers.filter(
        (candidate) => isGerberLayer(candidate) && candidate.visible,
      ),
      ...this.getCompositeSourceLayers(layer),
    ];
    let bounds = null;
    for (const candidate of candidates) {
      const next = getLayerRenderBounds(candidate);
      if (!next) continue;
      bounds = bounds
        ? {
            minX: Math.min(bounds.minX, next.minX),
            maxX: Math.max(bounds.maxX, next.maxX),
            minY: Math.min(bounds.minY, next.minY),
            maxY: Math.max(bounds.maxY, next.maxY),
          }
        : { ...next };
    }
    return bounds ? expandBounds(bounds, this.boardOutlineBoundsMarginMm) : null;
  }

  getCompositeOutlineSource(layer) {
    const selected =
      this.boardOutlineSelection !== BOARD_OUTLINE_AUTO &&
      this.boardOutlineSelection !== BOARD_OUTLINE_BOUNDS
        ? this.layers.find(
            (candidate) =>
              candidate.id === this.boardOutlineSelection && isGerberLayer(candidate),
          )
        : null;
    const outline = selected ??
      (this.boardOutlineSelection === BOARD_OUTLINE_AUTO
        ? this.findAutomaticBoardOutlineLayer()
        : null);
    if (outline && typeof outline.sourceContent === "string") {
      return {
        type: "outline",
        outline,
        // Clipping reparses the ordinary Gerber source, even if that layer is
        // displayed inverted. Keep the dependency bounds tied to the same raw
        // geometry rather than its expanded inverted display bounds.
        bounds: getLayerRawBounds(outline),
        allowBoundsFallback: this.boardOutlineSelection === BOARD_OUTLINE_AUTO,
      };
    }
    const bounds = this.getCompositeBoundsFallback(layer);
    return bounds ? { type: "bounds", bounds } : null;
  }

  getCompositeDefinitionKey(layer, sourceRendererIds, outlineSource) {
    const outlineKey = outlineSource?.type === "outline"
      ? (() => {
          const offset = normalizeLayerOffset(outlineSource.outline.offset);
          return `outline:${outlineSource.outline.id}:${outlineSource.outline.layerId}:${offset.x}:${offset.y}`;
        })()
      : outlineSource?.bounds
        ? `bounds:${outlineSource.bounds.minX}:${outlineSource.bounds.maxX}:${outlineSource.bounds.minY}:${outlineSource.bounds.maxY}`
        : "missing";
    return `${sourceRendererIds.join(",")}|${outlineKey}`;
  }

  setCompositeLayerError(layer, message) {
    const nextError = String(message || "Composite rendering failed");
    const changed = layer.error !== nextError;
    layer.error = nextError;
    if (layer.reportedError !== nextError) {
      layer.reportedError = nextError;
      this.addDiagnostic("error", `Composite failed: ${layer.name}`, nextError);
    }
    if (changed) this.scheduleCompositeLayerListRefresh();
  }

  clearCompositeLayerError(layer) {
    const changed = Boolean(layer.error || layer.renderError);
    layer.error = null;
    layer.reportedError = null;
    layer.renderError = null;
    if (changed) this.scheduleCompositeLayerListRefresh();
  }

  scheduleCompositeFatalRecovery(layer, error, operation = "composite layer") {
    if (!isFatalWasmRuntimeError(error)) return false;
    this.scheduleAuthoritativeRendererRecovery(layer, error, operation);
    return true;
  }

  scheduleAuthoritativeRendererRecovery(
    layer,
    error,
    operation = "renderer mutation",
  ) {
    this.invalidateRendererInteractionState();
    if (this.compositeSelection) {
      this.finishCompositeSelection(false, { skipRenderer: true });
    }
    if (isCompositeLayer(layer)) {
      layer.layerId = null;
      layer.rendererDefinitionKey = null;
      this.setCompositeLayerError(layer, getErrorMessage(error));
    }
    if (
      this.pendingFatalWasmRecovery ||
      this.isRecoveringWasmProcessor ||
      this.isWebGlContextLost
    ) {
      this.renderLayerList();
      this.updateUiState();
      return;
    }

    this.pendingFatalWasmRecovery = true;
    this.renderLayerList();
    this.updateUiState();
    void Promise.resolve().then(async () => {
      try {
        await this.recoverWasmProcessorAfterFatalError(operation, error);
      } catch (recoveryError) {
        console.error("[WASM] Failed to recover composite renderer:", recoveryError);
        this.addDiagnostic(
          "error",
          "Renderer recovery failed",
          getErrorMessage(recoveryError),
        );
      } finally {
        this.pendingFatalWasmRecovery = false;
        this.renderLayerList();
        this.updateUiState();
      }
    });
  }

  scheduleCompositeLayerListRefresh() {
    if (this.compositeLayerListRefreshPending) return;
    this.compositeLayerListRefreshPending = true;
    queueMicrotask(() => {
      this.compositeLayerListRefreshPending = false;
      this.renderLayerList();
    });
  }

  getCompositeDependencyLayerIds(additionalComposite = null) {
    const selectedLayerIds = this.getSelectedLayerIds();
    for (const composite of this.layers) {
      if (
        isCompositeLayer(composite) &&
        (composite.visible || composite === additionalComposite)
      ) {
        for (const sourceId of composite.sourceIds) {
          selectedLayerIds.add(sourceId);
        }
      }
    }
    return selectedLayerIds;
  }

  ensureCompositeRendererLayer(layer, selectedLayerIds = null) {
    if (!isCompositeLayer(layer)) return null;
    const sourceLayers = this.getCompositeSourceLayers(layer);
    if (sourceLayers.length !== layer.slotSourceIds.length) {
      this.setCompositeLayerError(
        layer,
        "One or more source layers are unavailable.",
      );
      return null;
    }
    selectedLayerIds ??= this.getCompositeDependencyLayerIds(layer);
    const sourceRendererIds = [];
    for (const source of sourceLayers) {
      const rendererId = this.getInvertedRenderLayerId(source, selectedLayerIds);
      if (
        this.pendingFatalWasmRecovery ||
        this.isRecoveringWasmProcessor ||
        this.isWebGlContextLost
      ) {
        return null;
      }
      if (source.inverted && !this.hasInvertedLayerCache(source)) {
        this.setCompositeLayerError(
          layer,
          `Inverted source is unavailable: ${source.name}`,
        );
        return null;
      }
      if (!hasRendererLayerId(rendererId)) {
        this.setCompositeLayerError(
          layer,
          `Source renderer is unavailable: ${source.name}`,
        );
        return null;
      }
      sourceRendererIds.push(rendererId);
    }
    const outlineSource = this.getCompositeOutlineSource(layer);
    if (!outlineSource) {
      this.setCompositeLayerError(
        layer,
        "Board outline or fallback bounds are unavailable.",
      );
      return null;
    }
    const primaryDefinitionKey = this.getCompositeDefinitionKey(
      layer,
      sourceRendererIds,
      outlineSource,
    );
    let effectiveOutlineSource = outlineSource;
    let definitionKey = primaryDefinitionKey;
    if (
      outlineSource.type === "outline" &&
      outlineSource.allowBoundsFallback &&
      layer.outlineFallbackForKey === primaryDefinitionKey
    ) {
      const fallbackBounds = this.getCompositeBoundsFallback(layer);
      if (fallbackBounds) {
        effectiveOutlineSource = { type: "bounds", bounds: fallbackBounds };
        definitionKey = `${primaryDefinitionKey}|auto-fallback:${fallbackBounds.minX}:${fallbackBounds.maxX}:${fallbackBounds.minY}:${fallbackBounds.maxY}`;
      } else {
        layer.outlineFallbackForKey = null;
      }
    }
    if (hasRendererLayerId(layer.layerId) && layer.rendererDefinitionKey === definitionKey) {
      return Number(layer.layerId);
    }
    if (!this.removeCompositeRendererLayer(layer)) return null;
    let createdLayerId = null;
    try {
      let layerId;
      const ids = new Uint32Array(sourceRendererIds);
      if (effectiveOutlineSource.type === "outline") {
        const outline = effectiveOutlineSource.outline;
        const offset = normalizeLayerOffset(outline.offset);
        if (typeof this.wasmProcessor.add_composite_layer_with_outline_content !== "function") {
          throw new Error("Composite outline rendering requires an updated WASM module.");
        }
        try {
          layerId = this.wasmProcessor.add_composite_layer_with_outline_content(
            ids,
            layer.visibleBitset,
            Boolean(layer.inverted),
            outline.layerId,
            outline.sourceContent,
            offset.x,
            offset.y,
          );
          layer.outlineFallbackForKey = null;
        } catch (outlineError) {
          if (isFatalWasmRuntimeError(outlineError)) throw outlineError;
          if (!effectiveOutlineSource.allowBoundsFallback) throw outlineError;
          const fallbackBounds = this.getCompositeBoundsFallback(layer);
          if (!fallbackBounds) throw outlineError;
          layerId = this.wasmProcessor.add_composite_layer_with_bounds(
            ids,
            layer.visibleBitset,
            Boolean(layer.inverted),
            fallbackBounds.minX,
            fallbackBounds.maxX,
            fallbackBounds.minY,
            fallbackBounds.maxY,
          );
          layer.outlineFallbackForKey = primaryDefinitionKey;
          definitionKey = `${primaryDefinitionKey}|auto-fallback:${fallbackBounds.minX}:${fallbackBounds.maxX}:${fallbackBounds.minY}:${fallbackBounds.maxY}`;
          if (layer.outlineFallbackWarningKey !== primaryDefinitionKey) {
            layer.outlineFallbackWarningKey = primaryDefinitionKey;
            this.addDiagnostic(
              "warning",
              `Composite outline fallback: ${layer.name}`,
              `${getErrorMessage(outlineError)}; using Bounds instead.`,
            );
          }
        }
      } else {
        const bounds = effectiveOutlineSource.bounds;
        layerId = this.wasmProcessor.add_composite_layer_with_bounds(
          ids,
          layer.visibleBitset,
          Boolean(layer.inverted),
          bounds.minX,
          bounds.maxX,
          bounds.minY,
          bounds.maxY,
        );
      }
      createdLayerId = Number(layerId);
      const rendererBounds = this.wasmProcessor.get_layer_boundary(createdLayerId);
      layer.layerId = createdLayerId;
      layer.rendererDefinitionKey = definitionKey;
      layer.bounds = {
        minX: rendererBounds.min_x,
        maxX: rendererBounds.max_x,
        minY: rendererBounds.min_y,
        maxY: rendererBounds.max_y,
      };
      this.clearCompositeLayerError(layer);
      return layer.layerId;
    } catch (error) {
      layer.layerId = null;
      layer.rendererDefinitionKey = null;
      let cleanupError = null;
      if (hasRendererLayerId(createdLayerId) && !isFatalWasmRuntimeError(error)) {
        try {
          this.wasmProcessor.remove_layer(createdLayerId);
        } catch (nextError) {
          if (!/Invalid layer_id/i.test(getErrorMessage(nextError))) {
            cleanupError = nextError;
          }
        }
      }
      if (cleanupError) {
        this.scheduleAuthoritativeRendererRecovery(
          layer,
          cleanupError,
          `failed composite ${layer.name} cleanup`,
        );
      } else if (!this.scheduleCompositeFatalRecovery(layer, error, `composite ${layer.name}`)) {
        this.setCompositeLayerError(layer, getErrorMessage(error));
      }
      return null;
    }
  }

  removeCompositeRendererLayer(layer) {
    if (!isCompositeLayer(layer)) return true;
    const rawLayerId = layer.layerId;
    const layerId = Number(rawLayerId);
    let removed = true;
    if (this.wasmProcessor && hasRendererLayerId(rawLayerId)) {
      try {
        this.wasmProcessor.remove_layer(layerId);
      } catch (error) {
        const message = getErrorMessage(error);
        if (/Invalid layer_id/i.test(message)) {
          // A source-side renderer cascade may already have removed it.
        } else {
          removed = false;
          this.scheduleAuthoritativeRendererRecovery(
            layer,
            error,
            `composite ${layer.name} removal`,
          );
        }
      }
    }
    layer.layerId = null;
    layer.rendererDefinitionKey = null;
    return removed;
  }

  invalidateCompositeRendererDefinitions() {
    for (const layer of this.layers) {
      if (isCompositeLayer(layer) && !this.removeCompositeRendererLayer(layer)) {
        return false;
      }
    }
    return true;
  }

  invalidateBoundsCompositeRendererDefinitions(changedGerberIds = null) {
    for (const layer of this.layers) {
      if (!isCompositeLayer(layer) || !hasRendererLayerId(layer.layerId)) continue;
      const outlineSource = this.getCompositeOutlineSource(layer);
      const usesBounds =
        outlineSource?.type === "bounds" ||
        String(layer.rendererDefinitionKey ?? "").includes("|auto-fallback:");
      if (!usesBounds) continue;
      if (
        changedGerberIds &&
        [...changedGerberIds].every((sourceId) => layer.sourceIds.includes(sourceId))
      ) {
        // Source bounds participate regardless of source visibility.
        continue;
      }
      if (!this.removeCompositeRendererLayer(layer)) return false;
    }
    return true;
  }

  invalidateCompositeDefinitionsForGerberSetChange(previousAutoOutlineId) {
    const nextAutoOutlineId = this.findAutomaticBoardOutlineLayer()?.id ?? null;
    if (
      this.boardOutlineSelection === BOARD_OUTLINE_AUTO &&
      previousAutoOutlineId !== nextAutoOutlineId
    ) {
      return this.invalidateCompositeRendererDefinitions();
    }
    return this.invalidateBoundsCompositeRendererDefinitions();
  }

  refreshCompositeLayerBounds(layer) {
    if (!isCompositeLayer(layer) || !hasRendererLayerId(layer.layerId)) {
      return;
    }
    const bounds = this.wasmProcessor.get_layer_boundary(layer.layerId);
    layer.bounds = {
      minX: bounds.min_x,
      maxX: bounds.max_x,
      minY: bounds.min_y,
      maxY: bounds.max_y,
    };
  }

  getInvertedFillSource(layer, selectedLayerIds) {
    const selectedOutlineLayer =
      this.boardOutlineSelection !== BOARD_OUTLINE_AUTO &&
      this.boardOutlineSelection !== BOARD_OUTLINE_BOUNDS
        ? this.layers.find((candidate) => candidate.id === this.boardOutlineSelection)
        : null;
    const outlineLayer =
      selectedOutlineLayer && selectedOutlineLayer.id !== layer.id
        ? selectedOutlineLayer
        : this.boardOutlineSelection === BOARD_OUTLINE_AUTO
          ? this.findAutomaticBoardOutlineLayer(layer)
          : null;

    if (outlineLayer && typeof outlineLayer.sourceContent === "string") {
      const outlineOffset = normalizeLayerOffset(outlineLayer.offset);
      return {
        type: "outline",
        key: `outline:${outlineLayer.id}:${outlineLayer.layerId}:${outlineOffset.x}:${outlineOffset.y}`,
        outlineLayer,
        outlineOffset,
        bounds: getLayerRawBounds(outlineLayer),
      };
    }

    return this.getInvertedBoundsFillSource(layer, selectedLayerIds);
  }

  getInvertedBoundsFillSource(layer, selectedLayerIds) {
    const rawBounds = this.getVisibleGerberBounds({ selectedLayerIds });
    if (!rawBounds) {
      return null;
    }
    const margin = this.boardOutlineBoundsMarginMm;
    const bounds = expandBounds(rawBounds, margin);

    return {
      type: "bounds",
      key: `bounds:${bounds.minX}:${bounds.maxX}:${bounds.minY}:${bounds.maxY}:margin:${margin}`,
      bounds,
    };
  }

  addInvertedLayerToProcessor(layer, fillSource, targetOffset) {
    const processor = this.wasmProcessor;
    if (fillSource.type === "outline") {
      if (typeof processor.add_inverted_layer_with_outline !== "function") {
        throw new Error("Inverted outline rendering requires an updated WASM module.");
      }
      this.reserveWasmInputCapacity(layer.sourceContent);
      this.reserveWasmInputCapacity(fillSource.outlineLayer.sourceContent);
      return processor.add_inverted_layer_with_outline(
        layer.sourceContent,
        fillSource.outlineLayer.sourceContent,
        targetOffset.x,
        targetOffset.y,
        fillSource.outlineOffset.x,
        fillSource.outlineOffset.y,
      );
    }

    if (typeof processor.add_inverted_layer_with_bounds !== "function") {
      throw new Error("Inverted bounds rendering requires an updated WASM module.");
    }
    this.reserveWasmInputCapacity(layer.sourceContent);
    return processor.add_inverted_layer_with_bounds(
      layer.sourceContent,
      targetOffset.x,
      targetOffset.y,
      fillSource.bounds.minX,
      fillSource.bounds.maxX,
      fillSource.bounds.minY,
      fillSource.bounds.maxY,
    );
  }

  getInvertedFillSourceBounds(fillSource) {
    return fillSource.type === "outline" ? fillSource.bounds : fillSource.bounds;
  }

  getInvertedLayerSourceKey(layer, fillSource, targetOffset) {
    return `target:${layer.layerId}:${targetOffset.x}:${targetOffset.y}|${fillSource.key}`;
  }

  hasInvertedLayerCache(layer) {
    return hasRendererLayerId(layer?.invertedLayerId);
  }

  getInvertedFallbackSourceKey(sourceKey, fallbackSource) {
    return `${sourceKey}|fallback:${fallbackSource.key}`;
  }

  getCurrentInvertedFallbackSourceKey(layer, selectedLayerIds, sourceKey) {
    const fallbackSource = this.getInvertedBoundsFillSource(layer, selectedLayerIds);
    return fallbackSource
      ? this.getInvertedFallbackSourceKey(sourceKey, fallbackSource)
      : null;
  }

  recoverAfterFatalInvertedLayerError(layer, error) {
    this.wasmMemoryExhausted = true;
    layer.inverted = false;
    layer.invertedLayerId = null;
    layer.invertedSourceKey = null;
    layer.invertedErrorKey = "fatal-wasm-error";
    layer.renderBounds = null;
    this.addDiagnostic(
      "error",
      `Inverted layer failed: ${layer.name}`,
      `${getErrorMessage(error)}; inverted rendering was disabled for this layer.`,
    );
    if (
      this.pendingFatalWasmRecovery ||
      this.isRecoveringWasmProcessor ||
      this.isWebGlContextLost
    ) {
      return;
    }
    this.pendingFatalWasmRecovery = true;
    void Promise.resolve().then(async () => {
      try {
        await this.recoverWasmProcessorAfterFatalError(
          `inverted layer ${layer.name}`,
          error,
        );
      } catch (recoveryError) {
        console.error("[WASM] Failed to recover inverted layer renderer:", recoveryError);
        this.addDiagnostic(
          "error",
          "Renderer recovery failed",
          getErrorMessage(recoveryError),
        );
      } finally {
        this.pendingFatalWasmRecovery = false;
        this.renderLayerList();
        this.updateUiState();
        this.requestRender();
      }
    });
  }

  getInvertedRenderLayerId(layer, selectedLayerIds) {
    if (!layer.inverted) {
      return layer.layerId;
    }
    if (typeof layer.sourceContent !== "string") {
      this.reportInvertedLayerWarningOnce(
        layer,
        "missing-source",
        "Reload files before using inverted layer rendering.",
      );
      return layer.layerId;
    }

    const processor = this.wasmProcessor;
    const fillSource = this.getInvertedFillSource(layer, selectedLayerIds);
    if (!processor || !fillSource) {
      this.reportInvertedLayerWarningOnce(
        layer,
        "missing-fill-source",
        "Inverted layer rendering needs a board outline or visible layer bounds.",
      );
      return layer.layerId;
    }

    const targetOffset = normalizeLayerOffset(layer.offset);
    const sourceKey = this.getInvertedLayerSourceKey(layer, fillSource, targetOffset);
    const hasInvertedCache = this.hasInvertedLayerCache(layer);
    if (
      hasInvertedCache &&
      (layer.invertedSourceKey === sourceKey ||
        layer.invertedSourceKey ===
          this.getCurrentInvertedFallbackSourceKey(layer, selectedLayerIds, sourceKey))
    ) {
      if (layer.invertedSourceKey === sourceKey) {
        layer.renderBounds = this.getInvertedFillSourceBounds(fillSource);
      }
      return layer.invertedLayerId;
    }
    if (!hasInvertedCache && layer.invertedErrorKey === sourceKey) {
      layer.renderBounds = null;
      return layer.layerId;
    }

    if (!this.removeInvertedLayerCache(layer)) return null;
    try {
      const invertedLayerId = this.addInvertedLayerToProcessor(
        layer,
        fillSource,
        targetOffset,
      );

      layer.invertedLayerId = Number(invertedLayerId);
      layer.invertedSourceKey = sourceKey;
      layer.invertedErrorKey = null;
      layer.renderBounds = this.getInvertedFillSourceBounds(fillSource);
      return layer.invertedLayerId;
    } catch (error) {
      if (isFatalWasmRuntimeError(error)) {
        this.recoverAfterFatalInvertedLayerError(layer, error);
        layer.renderBounds = null;
        return null;
      }
      const message = getErrorMessage(error);
      if (
        fillSource.type === "outline" &&
        this.boardOutlineSelection === BOARD_OUTLINE_AUTO
      ) {
        const fallbackSource = this.getInvertedBoundsFillSource(layer, selectedLayerIds);
        if (fallbackSource) {
          const fallbackKey = this.getInvertedFallbackSourceKey(
            sourceKey,
            fallbackSource,
          );
          try {
            const invertedLayerId = this.addInvertedLayerToProcessor(
              layer,
              fallbackSource,
              targetOffset,
            );
            layer.invertedLayerId = Number(invertedLayerId);
            layer.invertedSourceKey = fallbackKey;
            layer.invertedErrorKey = null;
            layer.renderBounds = fallbackSource.bounds;
            this.reportInvertedLayerWarningOnce(
              layer,
              `${sourceKey}:fallback`,
              `${message}; using visible layer bounds instead.`,
              "Inverted layer fallback",
            );
            return layer.invertedLayerId;
          } catch (fallbackError) {
            if (isFatalWasmRuntimeError(fallbackError)) {
              this.recoverAfterFatalInvertedLayerError(layer, fallbackError);
              layer.renderBounds = null;
              return null;
            }
            this.reportInvertedLayerWarningOnce(
              layer,
              fallbackKey,
              getErrorMessage(fallbackError),
            );
          }
        }
      }
      this.reportInvertedLayerWarningOnce(layer, sourceKey, message);
      layer.renderBounds = null;
      return layer.layerId;
    }
  }

  reportInvertedLayerWarningOnce(layer, key, message, title = "Inverted layer skipped") {
    if (layer.invertedErrorKey === key) return;
    layer.invertedErrorKey = key;
    this.addDiagnostic("warning", `${title}: ${layer.name}`, message);
  }

  removeInvertedLayerCache(layer) {
    const rawInvertedLayerId = layer?.invertedLayerId;
    const invertedLayerId = Number(rawInvertedLayerId);
    if (
      this.wasmProcessor &&
      rawInvertedLayerId !== undefined &&
      rawInvertedLayerId !== null &&
      Number.isFinite(invertedLayerId)
    ) {
      try {
        this.wasmProcessor.remove_layer(invertedLayerId);
        for (const composite of this.layers) {
          if (
            isCompositeLayer(composite) &&
            composite.sourceIds.includes(layer.id)
          ) {
            composite.layerId = null;
            composite.rendererDefinitionKey = null;
          }
        }
      } catch (error) {
        if (!/Invalid layer_id/i.test(getErrorMessage(error))) {
          this.scheduleAuthoritativeRendererRecovery(
            layer,
            error,
            `inverted layer ${layer.name} cache removal`,
          );
          return false;
        }
      }
    }

    if (layer) {
      layer.invertedLayerId = null;
      layer.invertedSourceKey = null;
      layer.invertedErrorKey = null;
      layer.renderBounds = null;
    }
    return true;
  }

  clearAllInvertedLayerCaches() {
    for (const layer of this.layers) {
      if (isCompositeLayer(layer)) continue;
      if (!this.removeInvertedLayerCache(layer)) return false;
    }
    return true;
  }

  getRenderLayerPayload() {
    const processor = this.wasmProcessor;
    const rendererChangedOrRecovering = () =>
      processor !== this.wasmProcessor ||
      this.pendingFatalWasmRecovery ||
      this.isRecoveringWasmProcessor ||
      this.isWebGlContextLost;
    const selectedLayerIds = this.getCompositeDependencyLayerIds();
    const activeLayerIds = [];
    const colorData = [];
    const blendModes = [];
    const defaultLayerAlpha = this.getCompositeAlpha();
    const isStack = this.isStackCompositeMode();
    const backgroundColor = this.isCanvasLight
      ? [248 / 255, 250 / 255, 252 / 255]
      : [2 / 255, 6 / 255, 23 / 255];

    const effectiveGerberRendererIds = new Map();
    for (const layer of this.layers) {
      if (isGerberLayer(layer) && selectedLayerIds.has(layer.id)) {
        const rendererId = this.getInvertedRenderLayerId(
          layer,
          selectedLayerIds,
        );
        if (rendererChangedOrRecovering()) return null;
        effectiveGerberRendererIds.set(
          layer.id,
          rendererId,
        );
      }
    }
    const gerberLayers = this.layers.filter(
      (layer) => !isDrillLayer(layer) && layer.visible,
    );
    const orderedGerberLayers = isStack
      ? [...gerberLayers].reverse()
      : gerberLayers;
    const drillLayerAlpha = 1;
    for (const layer of orderedGerberLayers) {
      const rendererLayerId = isCompositeLayer(layer)
        ? this.ensureCompositeRendererLayer(layer, selectedLayerIds)
        : effectiveGerberRendererIds.get(layer.id);
      if (rendererChangedOrRecovering()) return null;
      if (!hasRendererLayerId(rendererLayerId)) continue;
      activeLayerIds.push(rendererLayerId);
      colorData.push(
        layer.color[0],
        layer.color[1],
        layer.color[2],
        this.resolveLayerAlpha(layer, defaultLayerAlpha),
      );
      blendModes.push(isStack ? 1 : 0);
    }

    this.layers.forEach((layer) => {
      if (isDrillLayer(layer) && layer.visible && this.shouldRenderDrillOutline(layer)) {
        activeLayerIds.push(layer.outlineLayerId);
        colorData.push(
          layer.color[0],
          layer.color[1],
          layer.color[2],
          drillLayerAlpha,
        );
        blendModes.push(1);
      }
    });

    this.layers.forEach((layer) => {
      if (isDrillLayer(layer) && layer.visible) {
        activeLayerIds.push(layer.fillLayerId);
        colorData.push(
          backgroundColor[0],
          backgroundColor[1],
          backgroundColor[2],
          drillLayerAlpha,
        );
        blendModes.push(1);
      }
    });

    return {
      activeLayerIds: new Uint32Array(activeLayerIds),
      colorData: new Float32Array(colorData),
      blendModes: new Uint8Array(blendModes),
      alpha: 1,
    };
  }

  getCompositeAlpha() {
    return this.isStackCompositeMode() ? 1 : this.globalAlpha;
  }

  resolveLayerAlpha(layer, defaultAlpha = this.getCompositeAlpha()) {
    const layerAlpha = normalizeOptionalLayerAlpha(layer?.alpha);
    return layerAlpha === null ? clampAlpha(defaultAlpha) : layerAlpha;
  }

  renderGrid() {
    if (!this.grid || this.layers.length === 0) {
      this.clearGrid();
      return;
    }

    const rect = this.getViewportRect();
    const camera = this.camera;
    const state = this.gridRenderState;
    if (
      state.drawn &&
      state.rectWidth === rect.width &&
      state.rectHeight === rect.height &&
      state.canvasWidth === this.canvas.width &&
      state.canvasHeight === this.canvas.height &&
      state.zoom === camera.zoom &&
      state.offsetX === camera.offsetX &&
      state.offsetY === camera.offsetY &&
      state.flipX === camera.flipX &&
      state.flipY === camera.flipY &&
      state.unit === this.measurementUnit
    ) {
      return;
    }

    try {
      const bounds = this.getOverlayWorldBounds(rect);
      const spacing = bounds
        ? renderGridOverlay({
            overlay: this.gridOverlay,
            rect,
            bounds,
            unit: this.measurementUnit,
            worldToCanvasPoint: (point) =>
              worldToCanvasCoordinate({ point, canvas: this.canvas, camera: this.camera, rect }),
          })
        : null;
      if (!spacing) {
        this.gridOverlay.replaceChildren();
      }
      this.gridSpacingReadout.textContent = spacing ? formatGridSpacing(spacing) : "";
      this.gridSpacingPill.hidden = !spacing;
      state.drawn = true;
      state.rectWidth = rect.width;
      state.rectHeight = rect.height;
      state.canvasWidth = this.canvas.width;
      state.canvasHeight = this.canvas.height;
      state.zoom = camera.zoom;
      state.offsetX = camera.offsetX;
      state.offsetY = camera.offsetY;
      state.flipX = camera.flipX;
      state.flipY = camera.flipY;
      state.unit = this.measurementUnit;
    } catch (error) {
      // The grid is a visual aid; a failure must not stop the measurement
      // overlay from drawing. clearGrid() marks the grid as not drawn, so
      // the next frame retries.
      console.error("[Grid] Failed to draw grid:", error);
      this.clearGrid();
    }
  }

  clearGrid() {
    if (!this.gridRenderState.drawn && this.gridSpacingPill.hidden) {
      return;
    }
    this.gridOverlay.replaceChildren();
    this.gridSpacingReadout.textContent = "";
    this.gridSpacingPill.hidden = true;
    this.gridRenderState.drawn = false;
  }

  getOverlayWorldBounds(rect) {
    const corners = [
      [rect.left, rect.top],
      [rect.left + rect.width, rect.top + rect.height],
    ].map(([clientX, clientY]) => this.canvasPointToWorld(clientX, clientY));
    if (corners.some((corner) => !corner)) {
      return null;
    }
    const [a, b] = corners;
    return {
      minX: Math.min(a.x, b.x),
      maxX: Math.max(a.x, b.x),
      minY: Math.min(a.y, b.y),
      maxY: Math.max(a.y, b.y),
    };
  }

  renderMeasurements() {
    this.renderGrid();
    renderMeasurementOverlay({
      overlay: this.measurementOverlay,
      rect: this.getViewportRect(),
      measurements: this.measurements,
      rulerStartPoint: this.rulerStartPoint,
      rulerHoverPoint: this.rulerHoverPoint,
      worldToCanvasPoint: (point) => this.worldToCanvasPoint(point),
      unit: this.measurementUnit,
    });
  }

  getSelectedLayerIds() {
    const selectedIds = new Set();
    this.layers.forEach((layer) => {
      if (layer.visible) {
        selectedIds.add(layer.id);
      }
    });
    return selectedIds;
  }

  fitView() {
    const hadLazyViewportState =
      this.isLazyViewportPreviewActive() || this.isViewportTransformActive;
    this.cancelLazyViewportRender();
    const fitView = this.calculateFitView();
    if (!fitView) {
      if (hadLazyViewportState) {
        this.requestRender();
      }
      return;
    }

    // Supersede stale viewport work so only the fitted view is rendered.
    this.cancelPendingRenderFrame();

    this.camera.zoom = this.clampZoom(fitView.zoom);
    this.fitViewZoom = this.camera.zoom;
    this.camera.offsetX =
      fitView.targetX - fitView.centerX * this.getViewScaleX();
    this.camera.offsetY =
      fitView.targetY - fitView.centerY * this.getViewScaleY();

    this.resetSelectionCycle();
    this.requestRender();
    this.updateUiState();
  }

  getFitViewZoom() {
    const fitView = this.calculateFitView();
    if (!fitView) return null;
    return this.clampZoom(fitView.zoom);
  }

  calculateFitView() {
    const selectedLayerIds = this.getSelectedLayerIds();
    return calculateViewportFit({
      layers: this.getViewportFitLayers(selectedLayerIds),
      selectedLayerIds,
      canvas: this.canvas,
      drawer: this.drawer,
      isMobileLayout: () => this.drawerController.isMobileLayout(),
    });
  }

  getVisibleCanvasViewport() {
    return getVisibleCanvasViewport({
      canvas: this.canvas,
      drawer: this.drawer,
      isMobileLayout: () => this.drawerController.isMobileLayout(),
    });
  }

  canvasLocalPointToCorrected(x, y, rect) {
    const centerX = rect.width / 2;
    const centerY = rect.height / 2;
    const ndcX = ((x - centerX) / rect.width) * 2;
    const ndcY = -((y - centerY) / rect.height) * 2;
    const aspect = this.canvas.width / this.canvas.height;

    return {
      x: aspect > 1.0 ? ndcX * aspect : ndcX,
      y: aspect > 1.0 ? ndcY : ndcY / aspect,
    };
  }

  handleWheel(e) {
    e.preventDefault();
    if (this.isCanvasInteractionBlocked()) return;

    const zoomChange = Math.exp(-e.deltaY * this.getWheelZoomSensitivity(e));
    if (this.shouldRenderViewportRealtime()) {
      const canvasPoint = this.getClampedCanvasClientPoint(e.clientX, e.clientY);
      if (canvasPoint) {
        this.zoomAtCanvasPoint(canvasPoint.x, canvasPoint.y, zoomChange);
      }
      return;
    }

    if (this.isPanning || this.isTouching) {
      return;
    }

    this.prepareLazyViewportPreview();
    const canvasPoint = this.getClampedCanvasClientPoint(e.clientX, e.clientY);
    if (
      !canvasPoint ||
      !this.applyZoomAtCanvasPoint(canvasPoint.x, canvasPoint.y, zoomChange)
    ) {
      this.cancelLazyViewportRender();
      return;
    }

    this.resetSelectionCycle();
    this.updateLazyViewportTransform();
    this.zoomReadout.textContent = this.formatZoom();
    this.renderMeasurements();
    this.scheduleLazyViewportRender();
  }

  getWheelZoomSensitivity(e) {
    const baseSensitivity = 0.001;
    const trackpadSensitivity = 0.007;
    const isPixelMode = e.deltaMode === WheelEvent.DOM_DELTA_PIXEL;
    const absDeltaY = Math.abs(e.deltaY);
    const absDeltaX = Math.abs(e.deltaX);
    const hasFineDelta = absDeltaY > 0 && absDeltaY < 50;
    const hasFineHorizontalDelta = absDeltaX > 0 && absDeltaX < 50;

    return isPixelMode && (hasFineDelta || hasFineHorizontalDelta)
      ? trackpadSensitivity
      : baseSensitivity;
  }

  clampZoom(zoom) {
    return clampViewportZoom(zoom, this.camera.zoom, this.minZoom, this.maxZoom);
  }

  applyZoomAtCanvasPoint(clientX, clientY, zoomChange) {
    const didZoom = zoomCameraAtCanvasPoint({
      clientX,
      clientY,
      zoomChange,
      canvas: this.canvas,
      camera: this.camera,
      minZoom: this.minZoom,
      maxZoom: this.maxZoom,
      rect: this.getViewportRect(),
    });
    return didZoom;
  }

  getClampedCanvasClientPoint(clientX, clientY) {
    const rect = this.getViewportRect();
    if (rect.width === 0 || rect.height === 0) {
      return null;
    }

    return {
      x: Math.min(Math.max(clientX, rect.left), rect.right),
      y: Math.min(Math.max(clientY, rect.top), rect.bottom),
    };
  }

  zoomAtCanvasPoint(clientX, clientY, zoomChange) {
    if (this.applyZoomAtCanvasPoint(clientX, clientY, zoomChange)) {
      this.resetSelectionCycle();
      this.requestRender();
    }
  }

  prepareLazyViewportPreview() {
    this.flushPendingRenderFrame();
    this.clearViewportCssTransform();

    if (this.lazyViewportRenderState !== null) {
      return;
    }

    this.lazyViewportRenderState = this.captureViewportRenderState();
    this.syncRenderingModeControls();
  }

  captureViewportRenderState() {
    const rect = this.getViewportRect();
    if (rect.width === 0 || rect.height === 0) {
      return null;
    }

    return {
      rectWidth: rect.width,
      rectHeight: rect.height,
      canvasWidth: this.canvas.width,
      canvasHeight: this.canvas.height,
      viewScaleX: this.getViewScaleX(),
      viewScaleY: this.getViewScaleY(),
      offsetX: this.camera.offsetX,
      offsetY: this.camera.offsetY,
    };
  }

  getCurrentViewportRenderState(baseState) {
    return {
      rectWidth: baseState.rectWidth,
      rectHeight: baseState.rectHeight,
      canvasWidth: baseState.canvasWidth,
      canvasHeight: baseState.canvasHeight,
      viewScaleX: this.getViewScaleX(),
      viewScaleY: this.getViewScaleY(),
      offsetX: this.camera.offsetX,
      offsetY: this.camera.offsetY,
    };
  }

  updateLazyViewportTransform() {
    const baseState = this.lazyViewportRenderState;
    if (!baseState || baseState.viewScaleX === 0 || baseState.viewScaleY === 0) {
      return;
    }

    const originWorld = { x: 0, y: 0 };
    const basePoint = this.worldToCanvasPoint(originWorld, baseState);
    const currentPoint = this.worldToCanvasPoint(
      originWorld,
      this.getCurrentViewportRenderState(baseState),
    );
    if (!basePoint || !currentPoint) {
      return;
    }

    const scaleX = this.getViewScaleX() / baseState.viewScaleX;
    const scaleY = this.getViewScaleY() / baseState.viewScaleY;
    const translateX = currentPoint.x - basePoint.x * scaleX;
    const translateY = currentPoint.y - basePoint.y * scaleY;
    this.applyViewportCssTransform(
      `matrix(${scaleX}, 0, 0, ${scaleY}, ${translateX}, ${translateY})`,
      "0 0",
    );
  }

  isCanvasInteractionBlocked() {
    return (
      this.isLoadingLayers ||
      this.isWebGlContextLost ||
      this.isRestoringWebGlContext ||
      this.isRecoveringWasmProcessor ||
      this.pendingFatalWasmRecovery
    );
  }

  resetCanvasGestureState() {
    this.isPanning = false;
    this.pointerGestureDidPan = false;
    this.mouseGestureRendererGeneration = null;
    this.lastMousePos = { x: 0, y: 0 };
    this.mouseDownPos = { x: 0, y: 0 };

    this.isTouching = false;
    this.touches = [];
    this.initialPinchDistance = null;
    this.lastPinchDistance = null;
    this.lastTouchCenter = { x: 0, y: 0 };
    this.touchGestureRendererGeneration = null;
    this.resetTouchTapTracking();
    this.resetRulerTouch();
    this.cancelLazyViewportRender();
    this.syncRenderingModeControls();
  }

  invalidateRendererInteractionState() {
    this.rendererInteractionGeneration += 1;
    this.resetCanvasGestureState();
    this.cancelLayerReorderGesture();
  }

  handleMouseDown(e) {
    if (this.isCanvasInteractionBlocked()) return;
    if (this.isRulerActive) {
      if (e.button !== 0) return;
      e.preventDefault();
      this.handleRulerCanvasClick(e.clientX, e.clientY);
      return;
    }

    if (e.button === 2) return; // Ignore right-click
    if (!this.shouldRenderViewportRealtime() && this.isLazyViewportPreviewActive()) {
      return;
    }
    this.isPanning = true;
    this.mouseGestureRendererGeneration = this.rendererInteractionGeneration;
    this.pointerGestureDidPan = false;
    this.lastMousePos.x = e.clientX;
    this.lastMousePos.y = e.clientY;
    this.mouseDownPos.x = e.clientX;
    this.mouseDownPos.y = e.clientY;
    if (!this.shouldRenderViewportRealtime()) {
      this.prepareLazyViewportPreview();
    }
    this.syncRenderingModeControls();
  }

  handleMouseMove(e) {
    this.updateCursorReadout(e.clientX, e.clientY);
    if (this.isCanvasInteractionBlocked()) return;
    if (this.compositeSelection && !this.isPanning) {
      this.scheduleCompositeHover(e.clientX, e.clientY);
    }

    if (this.isRulerActive) {
      if (this.rulerStartPoint) {
        this.rulerHoverPoint = this.canvasPointToWorld(e.clientX, e.clientY);
        this.renderMeasurements();
      }
      return;
    }

    if (!this.isPanning) return;
    if (
      this.mouseGestureRendererGeneration !==
      this.rendererInteractionGeneration
    ) {
      this.resetCanvasGestureState();
      return;
    }

    const totalDeltaX = e.clientX - this.mouseDownPos.x;
    const totalDeltaY = e.clientY - this.mouseDownPos.y;

    if (this.shouldRenderViewportRealtime()) {
      if (
        Math.hypot(totalDeltaX, totalDeltaY) <=
        this.getViewportRelativeDistance(POINTER_TAP_MAX_MOVEMENT_VIEWPORT_RATIO)
      ) {
        return;
      }

      const deltaX = e.clientX - this.lastMousePos.x;
      const deltaY = e.clientY - this.lastMousePos.y;
      this.resetSelectionCycle();
      if (panCameraByScreenDelta({
        deltaX,
        deltaY,
        canvas: this.canvas,
        camera: this.camera,
        rect: this.getViewportRect(),
      })) {
        this.pointerGestureDidPan = true;
        this.lastMousePos.x = e.clientX;
        this.lastMousePos.y = e.clientY;
        this.requestRender();
      }
      return;
    }

    if (
      Math.hypot(totalDeltaX, totalDeltaY) <=
      this.getViewportRelativeDistance(POINTER_TAP_MAX_MOVEMENT_VIEWPORT_RATIO)
    ) {
      return;
    }

    const deltaX = e.clientX - this.lastMousePos.x;
    const deltaY = e.clientY - this.lastMousePos.y;
    this.resetSelectionCycle();
    if (panCameraByScreenDelta({
      deltaX,
      deltaY,
      canvas: this.canvas,
      camera: this.camera,
      rect: this.getViewportRect(),
    })) {
      this.pointerGestureDidPan = true;
      this.lastMousePos.x = e.clientX;
      this.lastMousePos.y = e.clientY;
      this.updateLazyViewportTransform();
      this.renderMeasurements();
    }
  }

  updateCursorReadout(clientX, clientY) {
    const worldPoint = this.canvasPointToWorld(clientX, clientY);
    if (!worldPoint) return;

    this.cursorReadout.textContent = `${worldPoint.x.toFixed(3)}, ${worldPoint.y.toFixed(3)}`;
  }

  handleRulerCanvasClick(clientX, clientY) {
    const point = this.canvasPointToWorld(clientX, clientY);
    if (!point) {
      return;
    }

    if (!this.rulerStartPoint) {
      this.rulerStartPoint = point;
      this.rulerHoverPoint = null;
    } else {
      this.measurements.push({
        start: this.rulerStartPoint,
        end: point,
      });
      this.rulerStartPoint = null;
      this.rulerHoverPoint = null;
      this.isRulerActive = false;
    }

    this.renderMeasurements();
    this.updateRulerControls();
  }

  canvasPointToWorld(clientX, clientY) {
    return canvasPointToWorldCoordinate({
      clientX,
      clientY,
      canvas: this.canvas,
      camera: this.camera,
      rect: this.getViewportRect(),
    });
  }

  worldToCanvasPoint(point, renderState = null) {
    return worldToCanvasCoordinate({
      point,
      canvas: this.canvas,
      camera: this.camera,
      renderState,
      rect: renderState ? null : this.getViewportRect(),
    });
  }

  getViewportRect() {
    const rect = this.measurementOverlay.getBoundingClientRect();
    if (rect.width > 0 && rect.height > 0) {
      return rect;
    }
    return this.canvas.getBoundingClientRect();
  }

  handleMouseUp(e) {
    if (!this.isPanning) return;

    if (
      this.isCanvasInteractionBlocked() ||
      this.mouseGestureRendererGeneration !==
        this.rendererInteractionGeneration
    ) {
      this.resetCanvasGestureState();
      return;
    }

    this.isPanning = false;
    this.mouseGestureRendererGeneration = null;

    // Reset transform
    this.clearViewportCssTransform();

    const canvasRect = this.canvas.getBoundingClientRect();
    if (canvasRect.width === 0 || canvasRect.height === 0) {
      this.pointerGestureDidPan = false;
      this.cancelLazyViewportRender();
      this.syncRenderingModeControls();
      return;
    }

    const totalDeltaX = e.clientX - this.mouseDownPos.x;
    const totalDeltaY = e.clientY - this.mouseDownPos.y;
    if (
      !this.pointerGestureDidPan &&
      e.type === "mouseup" &&
      e.button === 0 &&
      Math.hypot(totalDeltaX, totalDeltaY) <=
        this.getViewportRelativeDistance(POINTER_TAP_MAX_MOVEMENT_VIEWPORT_RATIO)
    ) {
      this.pointerGestureDidPan = false;
      this.cancelLazyViewportRender();
      this.syncRenderingModeControls();
      if (this.compositeSelection) {
        this.toggleCompositeAreaAtClient(e.clientX, e.clientY);
      } else {
        this.selectFeatureAtCanvasPoint(e.clientX, e.clientY, {
          inputType: "mouse",
        });
      }
      return;
    }

    this.resetSelectionCycle();
    if (this.pointerGestureDidPan) {
      panCameraByScreenDelta({
        deltaX: e.clientX - this.lastMousePos.x,
        deltaY: e.clientY - this.lastMousePos.y,
        canvas: this.canvas,
        camera: this.camera,
        rect: this.getViewportRect(),
      });
    } else {
      panCameraByScreenDelta({
        deltaX: totalDeltaX,
        deltaY: totalDeltaY,
        canvas: this.canvas,
        camera: this.camera,
        rect: this.getViewportRect(),
      });
    }
    this.pointerGestureDidPan = false;
    this.syncRenderingModeControls();

    this.requestRender();
  }

  selectFeatureAtCanvasPoint(clientX, clientY, { inputType = "mouse" } = {}) {
    const point = this.canvasPointToWorld(clientX, clientY);
    if (!point || !this.interactionsEnabled) {
      this.clearSelectedFeature();
      return;
    }

    const tolerance = this.getFeatureHitToleranceWorld(clientX, clientY, inputType);
    const shouldCycle = this.shouldCycleFeatureSelection(clientX, clientY, inputType);
    const hit = shouldCycle
      ? this.pickFeatureAcrossAllSources(
          point,
          tolerance,
          clientX,
          clientY,
        )
      : (
          this.pickFeatureWithProcessor(
            this.wasmProcessor,
            this.getVisibleDrillInteractionLayerIds(),
            point,
            tolerance,
            false,
          ) ??
          this.pickCompositeAreaAtCanvasPoint(clientX, clientY) ??
          this.pickFeatureWithProcessor(
            this.getFeaturePickingProcessorForGerber(),
            this.getVisibleGerberInteractionLayerIds(),
            point,
            tolerance,
            false,
          )
        );
    this.selectedFeature = hit ? this.attachLayerToSelectedFeature(hit) : null;
    if (this.selectedFeature) {
      this.lastFeaturePick = { x: clientX, y: clientY, inputType };
    } else {
      this.resetSelectionCycle();
    }
    this.updateUiState();
    this.renderMeasurements();
    this.requestRender();
  }

  pickCompositeAreaAtCanvasPoint(
    clientX,
    clientY,
    { afterClientLayerId = null } = {},
  ) {
    const pixel = this.getCompositeCanvasPixel(clientX, clientY);
    if (
      !pixel ||
      typeof this.wasmProcessor?.pick_composite_area !== "function"
    ) {
      return null;
    }

    let reachedAfterLayer = afterClientLayerId === null;
    for (const layer of this.layers) {
      if (!isCompositeLayer(layer) || !layer.visible || layer.error) continue;
      if (!reachedAfterLayer) {
        if (layer.id === afterClientLayerId) reachedAfterLayer = true;
        continue;
      }
      try {
        const layerId = this.ensureCompositeRendererLayer(layer);
        if (!hasRendererLayerId(layerId)) continue;
        const coverageCode = Number(
          this.wasmProcessor.pick_composite_area(
            layerId,
            pixel.x,
            pixel.y,
            this.getViewScaleX(),
            this.getViewScaleY(),
            this.camera.offsetX,
            this.camera.offsetY,
          ),
        );
        if (Number.isInteger(coverageCode) && coverageCode >= 0) {
          return {
            layerId,
            featureId: coverageCode,
            coverageCode,
            featureType: "composite-area",
          };
        }
      } catch (error) {
        if (
          this.scheduleCompositeFatalRecovery(
            layer,
            error,
            `composite area pick ${layer.name}`,
          )
        ) {
          return null;
        }
        this.addDiagnostic(
          "warning",
          `Composite area pick failed: ${layer.name}`,
          getErrorMessage(error),
        );
      }
    }
    return null;
  }

  pickFeatureAcrossAllSources(point, tolerance, clientX, clientY) {
    const drillIds = this.getVisibleDrillInteractionLayerIds();
    const gerberProcessor = this.getFeaturePickingProcessorForGerber();
    const gerberIds = this.getVisibleGerberInteractionLayerIds();
    const drillFirst = () =>
      this.pickFeatureWithProcessor(
        this.wasmProcessor,
        drillIds,
        point,
        tolerance,
        false,
      );
    const gerberFirst = () =>
      this.pickFeatureWithProcessor(
        gerberProcessor,
        gerberIds,
        point,
        tolerance,
        false,
      );
    const compositeFirst = () =>
      this.pickCompositeAreaAtCanvasPoint(clientX, clientY);
    const ordinaryNextWithoutWrap = (processor, layerIds, first) => {
      const next = this.pickFeatureWithProcessor(
        processor,
        layerIds,
        point,
        tolerance,
        true,
      );
      return next && !this.isSameFeatureHit(next, first) ? next : null;
    };

    if (isCompositeAreaSelection(this.selectedFeature)) {
      return (
        this.pickCompositeAreaAtCanvasPoint(clientX, clientY, {
          afterClientLayerId: this.selectedFeature.layer.id,
        }) ??
        gerberFirst() ??
        drillFirst() ??
        compositeFirst()
      );
    }

    if (isDrillLayer(this.selectedFeature?.layer)) {
      const first = drillFirst();
      return (
        ordinaryNextWithoutWrap(this.wasmProcessor, drillIds, first) ??
        compositeFirst() ??
        gerberFirst() ??
        first
      );
    }

    const first = gerberFirst();
    return (
      ordinaryNextWithoutWrap(gerberProcessor, gerberIds, first) ??
      drillFirst() ??
      compositeFirst() ??
      first
    );
  }

  isSameFeatureHit(left, right) {
    return (
      left !== null &&
      right !== null &&
      Number(left?.layerId) === Number(right?.layerId) &&
      Number(left?.featureId) === Number(right?.featureId)
    );
  }

  isSelectedFeatureHit(feature) {
    return (
      Number(feature?.layerId) === Number(this.selectedFeature?.layerId) &&
      Number(feature?.featureId) === Number(this.selectedFeature?.featureId)
    );
  }

  pickFeatureWithProcessor(processor, layerIds, point, tolerance, shouldCycle) {
    if (
      !processor ||
      layerIds.length === 0 ||
      typeof processor.pick_interaction_feature !== "function"
    ) {
      return null;
    }

    const selectedLayerId = Number(this.selectedFeature?.layerId);
    const canCycle =
      shouldCycle &&
      Number.isFinite(selectedLayerId) &&
      layerIds.includes(selectedLayerId) &&
      typeof processor.pick_interaction_feature_after === "function";
    const packedLayerIds = new Uint32Array(layerIds);
    return canCycle
      ? processor.pick_interaction_feature_after(
          packedLayerIds,
          point.x,
          point.y,
          tolerance,
          this.selectedFeature.layerId,
          this.selectedFeature.featureId,
        )
      : processor.pick_interaction_feature(
          packedLayerIds,
          point.x,
          point.y,
          tolerance,
        );
  }

  clearSelectedFeature({ refresh = true, resetCycle = true } = {}) {
    if (!this.selectedFeature) {
      if (resetCycle) {
        this.resetSelectionCycle();
      }
      return;
    }
    this.selectedFeature = null;
    if (resetCycle) {
      this.resetSelectionCycle();
    }
    if (!refresh) return;
    this.updateUiState();
    this.renderMeasurements();
    this.requestRender();
  }

  clearSelectedCompositeAreaForLayer(layer) {
    if (
      !isCompositeAreaSelection(this.selectedFeature) ||
      this.selectedFeature.layer !== layer
    ) {
      return false;
    }
    this.clearSelectedFeature({ refresh: false });
    return true;
  }

  resetSelectionCycle() {
    this.lastFeaturePick = null;
  }

  getViewportRelativeDistance(ratio) {
    const rect = this.getViewportRect();
    const basis = Math.min(rect.width, rect.height);
    if (!Number.isFinite(basis) || basis <= 0) {
      return 0;
    }
    return basis * ratio;
  }

  shouldCycleFeatureSelection(clientX, clientY, inputType) {
    if (!this.selectedFeature || !this.lastFeaturePick) {
      return false;
    }
    if (this.lastFeaturePick.inputType !== inputType) {
      return false;
    }

    const radius = inputType === "touch"
      ? this.getViewportRelativeDistance(FEATURE_CYCLE_TOUCH_VIEWPORT_RATIO)
      : this.getViewportRelativeDistance(FEATURE_CYCLE_MOUSE_VIEWPORT_RATIO);
    return (
      radius > 0 &&
      Math.hypot(
        clientX - this.lastFeaturePick.x,
        clientY - this.lastFeaturePick.y,
      ) <= radius
    );
  }

  clearSelectedFeatureForHiddenLayer(layer) {
    if (!layer.visible && this.selectedFeature?.layerId === this.getLayerInteractionLayerId(layer)) {
      this.clearSelectedFeature();
    }
  }

  attachLayerToSelectedFeature(feature) {
    const layerId = Number(feature?.layerId);
    const featureId = Number(feature?.featureId);
    if (!Number.isFinite(layerId) || !Number.isFinite(featureId)) {
      return null;
    }

    const layer = this.layers.find(
      (candidate) => this.getLayerInteractionLayerId(candidate) === layerId,
    );
    if (!layer || !layer.visible) {
      return null;
    }

    return {
      ...feature,
      layerId,
      featureId,
      layer,
    };
  }

  getSelectedFeatureLayer() {
    if (!this.selectedFeature) return null;
    return this.layers.find(
      (layer) =>
        this.getLayerInteractionLayerId(layer) === this.selectedFeature.layerId,
    ) ?? null;
  }

  clearSelectedFeatureIfUnavailable() {
    const layer = this.getSelectedFeatureLayer();
    if (this.selectedFeature && (!layer || !layer.visible)) {
      this.clearSelectedFeature();
      return true;
    }
    return false;
  }

  getVisibleGerberInteractionLayerIds() {
    const layerIds = [];
    // this.layers follows the layer-list UI order (top-to-bottom). Rust scans
    // ids in reverse, so pass bottom-to-top ids for top-first picking.
    for (const layer of [...this.layers].reverse()) {
      if (layer.visible && isGerberLayer(layer)) {
        layerIds.push(layer.layerId);
      }
    }
    return layerIds.filter(Number.isFinite);
  }

  getVisibleDrillInteractionLayerIds() {
    const layerIds = [];
    // Drill layers are rendered in this.layers order, so the same order is
    // bottom-to-top for Rust's reverse scan.
    for (const layer of this.layers) {
      if (layer.visible && isDrillLayer(layer)) {
        layerIds.push(layer.outlineLayerId);
      }
    }
    return layerIds.filter(Number.isFinite);
  }

  getLayerInteractionLayerId(layer) {
    return isDrillLayer(layer) ? layer?.outlineLayerId : layer?.layerId;
  }

  getFeatureHitToleranceWorld(clientX, clientY, inputType = "mouse") {
    const point = this.canvasPointToWorld(clientX, clientY);
    const radius = inputType === "touch"
      ? this.getViewportRelativeDistance(FEATURE_PICK_TOUCH_VIEWPORT_RATIO)
      : this.getViewportRelativeDistance(FEATURE_PICK_MOUSE_VIEWPORT_RATIO);
    const offsetPoint = this.canvasPointToWorld(clientX + radius, clientY);
    if (!point || !offsetPoint) {
      return 0.05;
    }
    return Math.max(
      0.01,
      Math.hypot(offsetPoint.x - point.x, offsetPoint.y - point.y),
    );
  }

  // Touch event handlers
  handleTouchStart(e) {
    e.preventDefault();
    if (this.isCanvasInteractionBlocked()) return;

    if (
      !this.isTouching &&
      !this.shouldRenderViewportRealtime() &&
      this.isLazyViewportPreviewActive()
    ) {
      return;
    }

    this.isTouching = true;
    this.touchGestureRendererGeneration = this.rendererInteractionGeneration;
    this.touches = Array.from(e.touches);
    this.syncRenderingModeControls();

    if (this.isRulerActive) {
      if (this.touches.length === 1) {
        this.startRulerTouch(this.touches[0]);
        return;
      }

      this.resetRulerTouch();
    }

    if (this.touches.length === 2) {
      this.cancelTouchTapTracking();
      this.resetSelectionCycle();
      this.touchGestureWasMultitouch = true;
      // Two-finger gesture: pinch-to-zoom
      this.initialPinchDistance = this.calculateTouchDistance(
        this.touches[0],
        this.touches[1],
      );
      this.lastPinchDistance = this.initialPinchDistance;

      const center = this.getTouchCenter(this.touches[0], this.touches[1]);
      this.lastTouchCenter = center;
      if (!this.shouldRenderViewportRealtime()) {
        this.prepareLazyViewportPreview();
      }
    } else if (this.touches.length === 1) {
      this.startTouchTapTracking(this.touches[0]);
      // Single finger: pan
      const center = {
        x: this.touches[0].clientX,
        y: this.touches[0].clientY,
      };
      this.lastTouchCenter = center;
      if (!this.shouldRenderViewportRealtime()) {
        this.prepareLazyViewportPreview();
      }
    } else {
      this.cancelTouchTapTracking();
      this.resetSelectionCycle();
      this.touchGestureWasMultitouch = true;
    }
  }

  handleTouchMove(e) {
    e.preventDefault();

    if (!this.isTouching) return;
    if (
      this.isCanvasInteractionBlocked() ||
      this.touchGestureRendererGeneration !==
        this.rendererInteractionGeneration
    ) {
      this.resetCanvasGestureState();
      return;
    }

    this.touches = Array.from(e.touches);

    if (this.activeRulerTouchIdentifier !== null) {
      const touch = this.findTouchByIdentifier(
        this.touches,
        this.activeRulerTouchIdentifier,
      );

      if (!this.isRulerActive || this.touches.length !== 1 || !touch) {
        this.resetRulerTouch();
        return;
      }

      this.updateRulerTouch(touch);
      return;
    }

    if (this.touches.length === 2) {
      this.cancelTouchTapTracking();
      this.resetSelectionCycle();
      this.touchGestureWasMultitouch = true;
      // Two-finger gesture: pinch-to-zoom + pan
      const currentDistance = this.calculateTouchDistance(
        this.touches[0],
        this.touches[1],
      );
      const currentCenter = this.getTouchCenter(
        this.touches[0],
        this.touches[1],
      );

      if (!this.shouldRenderViewportRealtime()) {
        let didUpdate = false;
        if (this.lastPinchDistance !== null) {
          didUpdate = this.applyZoomAtCanvasPoint(
            currentCenter.x,
            currentCenter.y,
            currentDistance / this.lastPinchDistance,
          ) || didUpdate;
          this.lastPinchDistance = currentDistance;
        }
        didUpdate = panCameraByScreenDelta({
          deltaX: currentCenter.x - this.lastTouchCenter.x,
          deltaY: currentCenter.y - this.lastTouchCenter.y,
          canvas: this.canvas,
          camera: this.camera,
          rect: this.getViewportRect(),
        }) || didUpdate;
        this.lastTouchCenter = currentCenter;
        if (didUpdate) {
          this.updateLazyViewportTransform();
          this.renderMeasurements();
        }
        return;
      }

      // Handle pinch zoom
      if (this.lastPinchDistance !== null) {
        const zoomChange = currentDistance / this.lastPinchDistance;
        this.zoomAtCanvasPoint(currentCenter.x, currentCenter.y, zoomChange);

        this.lastPinchDistance = currentDistance;
      }

      // Handle pan
      const deltaX = currentCenter.x - this.lastTouchCenter.x;
      const deltaY = currentCenter.y - this.lastTouchCenter.y;
      panCameraByScreenDelta({
        deltaX,
        deltaY,
        canvas: this.canvas,
        camera: this.camera,
        rect: this.getViewportRect(),
      });

      this.lastTouchCenter = currentCenter;
      this.requestRender();
    } else if (this.touches.length === 1) {
      if (this.isRulerActive) {
        return;
      }

      // Single finger: pan
      const currentPos = {
        x: this.touches[0].clientX,
        y: this.touches[0].clientY,
      };
      this.updateTouchTapTracking(this.touches[0]);
      if (this.touchTapCandidate) {
        return;
      }

      this.resetSelectionCycle();
      if (!this.shouldRenderViewportRealtime()) {
        if (panCameraByScreenDelta({
          deltaX: currentPos.x - this.lastTouchCenter.x,
          deltaY: currentPos.y - this.lastTouchCenter.y,
          canvas: this.canvas,
          camera: this.camera,
          rect: this.getViewportRect(),
        })) {
          this.updateLazyViewportTransform();
          this.renderMeasurements();
        }
        this.lastTouchCenter = currentPos;
        return;
      }

      const deltaX = currentPos.x - this.lastTouchCenter.x;
      const deltaY = currentPos.y - this.lastTouchCenter.y;
      panCameraByScreenDelta({
        deltaX,
        deltaY,
        canvas: this.canvas,
        camera: this.camera,
        rect: this.getViewportRect(),
      });

      this.lastTouchCenter = currentPos;
      this.requestRender();
    } else if (this.touches.length > 2) {
      this.cancelTouchTapTracking();
      this.resetSelectionCycle();
      this.touchGestureWasMultitouch = true;
    }
  }

  handleTouchEnd(e) {
    e.preventDefault();

    if (!this.isTouching && this.activeRulerTouchIdentifier === null) {
      return;
    }
    if (
      this.isCanvasInteractionBlocked() ||
      this.touchGestureRendererGeneration !==
        this.rendererInteractionGeneration
    ) {
      this.resetCanvasGestureState();
      return;
    }

    this.touches = Array.from(e.touches);

    if (this.activeRulerTouchIdentifier !== null) {
      const activeTouch = this.findTouchByIdentifier(
        this.touches,
        this.activeRulerTouchIdentifier,
      );

      if (!activeTouch) {
        if (e.type === "touchend") {
          this.commitRulerTouch();
        } else {
          this.resetRulerTouch();
        }
      }

      if (this.touches.length === 0) {
        this.isTouching = false;
        this.touchGestureRendererGeneration = null;
        this.syncRenderingModeControls();
      }

      return;
    }

    if (e.type !== "touchend") {
      this.commitLazyTouchViewportChange(e);
      this.resetTouchTapTracking();
      this.initialPinchDistance = null;
      this.lastPinchDistance = null;

      if (this.touches.length === 0) {
        this.resetTouchViewportGesture();
        this.isTouching = false;
        this.touchGestureRendererGeneration = null;
      } else {
        this.isTouching = true;
        this.resetSelectionCycle();
        this.touchGestureWasMultitouch = true;

        if (this.touches.length >= 2) {
          this.initialPinchDistance = this.calculateTouchDistance(
            this.touches[0],
            this.touches[1],
          );
          this.lastPinchDistance = this.initialPinchDistance;
          this.lastTouchCenter = this.getTouchCenter(
            this.touches[0],
            this.touches[1],
          );
        } else {
          this.lastTouchCenter = {
            x: this.touches[0].clientX,
            y: this.touches[0].clientY,
          };
        }

        if (!this.shouldRenderViewportRealtime()) {
          this.prepareLazyViewportPreview();
        }
      }
      this.syncRenderingModeControls();
      return;
    }

    if (this.touches.length > 0 && this.touches.length < 2) {
      // Reset pinch state
      this.initialPinchDistance = null;
      this.lastPinchDistance = null;
    }

    if (this.touches.length === 0) {
      if (!this.commitTouchTapSelection(e)) {
        this.commitLazyTouchViewportChange(e);
      }
      this.initialPinchDistance = null;
      this.lastPinchDistance = null;
      this.resetTouchTapTracking();
      this.resetTouchViewportGesture();
      // All touches ended
      this.isTouching = false;
      this.touchGestureRendererGeneration = null;
      this.syncRenderingModeControls();
    } else if (this.touches.length === 1) {
      this.cancelTouchTapTracking();
      this.resetSelectionCycle();
      this.touchGestureWasMultitouch = true;
      // Transitioned from multi-touch to single touch
      const center = {
        x: this.touches[0].clientX,
        y: this.touches[0].clientY,
      };
      this.lastTouchCenter = center;
      if (
        !this.shouldRenderViewportRealtime() &&
        !this.isLazyViewportPreviewActive()
      ) {
        this.prepareLazyViewportPreview();
      }
    }
  }

  commitLazyTouchViewportChange(event) {
    if (this.shouldRenderViewportRealtime()) {
      return false;
    }

    if (
      this.touchTapCandidate ||
      (!this.isViewportTransformActive && this.lazyViewportRenderState === null)
    ) {
      return false;
    }

    this.clearViewportCssTransform();
    this.resetSelectionCycle();
    this.requestRender();
    return true;
  }

  resetTouchViewportGesture() {
    this.cancelLazyViewportRender();
  }

  startTouchTapTracking(touch) {
    const point = {
      x: touch.clientX,
      y: touch.clientY,
    };
    this.touchStartPoint = point;
    this.touchTapPoint = point;
    this.touchTapIdentifier = touch.identifier;
    this.touchTapCandidate = true;
    this.touchGestureWasMultitouch = false;
  }

  updateTouchTapTracking(touch) {
    if (
      !this.touchTapCandidate ||
      this.touchTapIdentifier !== touch.identifier ||
      !this.touchStartPoint
    ) {
      return;
    }

    const point = {
      x: touch.clientX,
      y: touch.clientY,
    };
    this.touchTapPoint = point;
    if (
      Math.hypot(
        point.x - this.touchStartPoint.x,
        point.y - this.touchStartPoint.y,
      ) > this.getViewportRelativeDistance(TOUCH_TAP_MAX_MOVEMENT_VIEWPORT_RATIO)
    ) {
      this.touchTapCandidate = false;
    }
  }

  commitTouchTapSelection(event) {
    if (
      event.type !== "touchend" ||
      !this.touchTapCandidate ||
      this.touchGestureWasMultitouch ||
      this.touchTapIdentifier === null
    ) {
      return false;
    }

    const endedTouch = Array.from(event.changedTouches).find(
      (touch) => touch.identifier === this.touchTapIdentifier,
    );
    if (!endedTouch) {
      return false;
    }

    this.updateTouchTapTracking(endedTouch);
    if (!this.touchTapCandidate) {
      return false;
    }

    const point = {
      x: endedTouch.clientX,
      y: endedTouch.clientY,
    };
    if (this.compositeSelection) {
      this.toggleCompositeAreaAtClient(point.x, point.y);
    } else {
      this.selectFeatureAtCanvasPoint(point.x, point.y, { inputType: "touch" });
    }
    return true;
  }

  cancelTouchTapTracking() {
    this.touchTapCandidate = false;
  }

  resetTouchTapTracking() {
    this.touchStartPoint = null;
    this.touchTapPoint = null;
    this.touchTapIdentifier = null;
    this.touchTapCandidate = false;
    this.touchGestureWasMultitouch = false;
  }

  startRulerTouch(touch) {
    const point = {
      x: touch.clientX,
      y: touch.clientY,
    };

    this.activeRulerTouchIdentifier = touch.identifier;
    this.rulerTouchStartPoint = point;
    this.rulerTouchPoint = point;
    this.updateCursorReadout(point.x, point.y);
    this.updateRulerTouchPreview(point.x, point.y);
  }

  updateRulerTouch(touch) {
    const point = {
      x: touch.clientX,
      y: touch.clientY,
    };

    this.rulerTouchPoint = point;
    this.updateCursorReadout(point.x, point.y);
    this.updateRulerTouchPreview(point.x, point.y);
  }

  updateRulerTouchPreview(clientX, clientY) {
    if (!this.rulerStartPoint) return;

    this.rulerHoverPoint = this.canvasPointToWorld(clientX, clientY);
    this.renderMeasurements();
  }

  commitRulerTouch() {
    const touchPoint = this.rulerStartPoint
      ? this.rulerTouchPoint
      : this.rulerTouchStartPoint;

    this.resetRulerTouch();

    if (!touchPoint) return;

    this.handleRulerCanvasClick(touchPoint.x, touchPoint.y);
  }

  resetRulerTouch() {
    this.activeRulerTouchIdentifier = null;
    this.rulerTouchStartPoint = null;
    this.rulerTouchPoint = null;
  }

  findTouchByIdentifier(touches, identifier) {
    return touches.find((touch) => touch.identifier === identifier) ?? null;
  }

  calculateTouchDistance(touch1, touch2) {
    const dx = touch2.clientX - touch1.clientX;
    const dy = touch2.clientY - touch1.clientY;
    return Math.sqrt(dx * dx + dy * dy);
  }

  getTouchCenter(touch1, touch2) {
    return {
      x: (touch1.clientX + touch2.clientX) / 2,
      y: (touch1.clientY + touch2.clientY) / 2,
    };
  }

  updateLayerColor(layerId, color, alpha = undefined) {
    if (this.compositeSelection) return;
    const layer = this.layers.find((l) => l.id === layerId);
    if (!layer) return;

    if (Array.isArray(color)) {
      layer.color = color.slice(0, 3).map((channel) => {
        const value = Number(channel);
        return Number.isFinite(value) ? Math.min(1, Math.max(0, value)) : 0;
      });
    } else {
      const hexColor = String(color ?? "");
      const r = parseInt(hexColor.substr(1, 2), 16) / 255;
      const g = parseInt(hexColor.substr(3, 2), 16) / 255;
      const b = parseInt(hexColor.substr(5, 2), 16) / 255;
      layer.color = [r, g, b].map((channel) =>
        Number.isFinite(channel) ? channel : 0,
      );
    }
    if (!isDrillLayer(layer) && alpha !== undefined) {
      layer.alpha = normalizeOptionalLayerAlpha(alpha);
    }
    this.requestRender();
    this.updateUiState();
  }

  createCompositeLayerRecord(result, { visibleBitset = null, temporary = false } = {}) {
    const sourceIds = [...result.sourceIds];
    const slotSourceIds = result.slotSourceIds
      ? [...result.slotSourceIds]
      : [...sourceIds];
    const resolvedBitset =
      visibleBitset ??
      result.visibleBitset ??
      (result.presetCommand === "none"
        ? new Uint8Array(getCompositeBitsetByteLength(slotSourceIds.length))
        : createCompositePresetBitset(
            slotSourceIds.length,
            result.presetCommand ?? "union",
          ));
    return {
      id: temporary ? "composite-create-draft" : null,
      layerId: null,
      kind: COMPOSITE_LAYER_KIND,
      name: result.name,
      visible: true,
      color: null,
      alpha: null,
      inverted: false,
      sourceIds,
      slotSourceIds,
      visibleBitset: resolvedBitset,
      rendererDefinitionKey: null,
      bounds: null,
      renderBounds: null,
      error: null,
    };
  }

  async createCompositeLayer(dialogState = null) {
    if (this.isRendererBusy()) return;
    const defaultName =
      dialogState?.defaultName ?? `Composite ${this.nextCompositeNumber}`;
    const result = await this.compositeLayerDialog.openCreate(
      defaultName,
      dialogState,
    );
    if (!result || this.isRendererBusy()) {
      this.focusCreateCompositeButton();
      return;
    }

    if (result.enterSelection) {
      const draftLayer = this.createCompositeLayerRecord(result, {
        visibleBitset: result.selectionBitset,
        temporary: true,
      });
      if (
        this.startCompositeSelection(draftLayer, {
          createDialogState: result.createDialogState,
        })
      ) {
        return;
      }
      this.removeCompositeRendererLayer(draftLayer);
      return this.createCompositeLayer(result.createDialogState);
    }

    const layer = this.createCompositeLayerRecord(result);
    this.prepareLayerMetadata(layer);
    this.layers.unshift(layer);
    this.nextCompositeNumber += 1;
    this.ensureCompositeRendererLayer(layer);
    this.renderLayerList();
    this.requestRender();
    this.updateUiState();
    this.focusLayerActionButton(layer.id);
  }

  async editCompositeLayer(layer) {
    if (!isCompositeLayer(layer) || this.isRendererBusy()) return;
    const previousState = {
      name: layer.name,
      sourceIds: [...layer.sourceIds],
      slotSourceIds: [...layer.slotSourceIds],
      visibleBitset: layer.visibleBitset,
      bounds: layer.bounds ? { ...layer.bounds } : null,
      renderBounds: layer.renderBounds ? { ...layer.renderBounds } : null,
      error: layer.error,
      reportedError: layer.reportedError,
      renderError: layer.renderError,
      outlineFallbackForKey: layer.outlineFallbackForKey,
      outlineFallbackWarningKey: layer.outlineFallbackWarningKey,
    };
    const result = await this.compositeLayerDialog.openEdit(layer);
    if (!result || this.isRendererBusy() || !this.layers.includes(layer)) return;
    try {
      const previousSlots = [...layer.slotSourceIds];
      const previousBitset = layer.visibleBitset;
      // Older test doubles and integrations may omit the explicit flag. Keep
      // their prior behavior while allowing the dialog to transfer a clean
      // reorder/name draft without scanning or replacing the bitset.
      const bitsetDirty = result.bitsetDirty ?? Boolean(result.visibleBitset);
      const reconciled = result.visibleBitset
        ? {
            sourceIds: [...result.sourceIds],
            slotSourceIds: [...result.slotSourceIds],
            visibleBitset: bitsetDirty
              ? result.visibleBitset
              : previousBitset,
          }
        : reconcileCompositeSources(layer, result.sourceIds);
      const slotsChanged =
        previousSlots.length !== reconciled.slotSourceIds.length ||
        previousSlots.some(
          (sourceId, index) => sourceId !== reconciled.slotSourceIds[index],
        );
      layer.name = result.name;
      layer.sourceIds = reconciled.sourceIds;
      layer.slotSourceIds = reconciled.slotSourceIds;
      layer.visibleBitset = reconciled.visibleBitset;
      if (slotsChanged || bitsetDirty) {
        this.clearSelectedCompositeAreaForLayer?.(layer);
      }
      if (slotsChanged) {
        if (!this.removeCompositeRendererLayer(layer)) return;
        if (layer.visible) this.ensureCompositeRendererLayer(layer);
      } else if (
        bitsetDirty &&
        hasRendererLayerId(layer.layerId)
      ) {
        this.wasmProcessor.set_composite_visible_bits(
          layer.layerId,
          layer.visibleBitset,
        );
        this.refreshCompositeLayerBounds(layer);
      }
      this.renderLayerList();
      this.requestRender();
      this.updateUiState();
      if (result.enterSelection) {
        if (!this.startCompositeSelection(layer, { cancelLayerState: previousState })) {
          this.restoreCompositeLayerState(layer, previousState);
          this.renderLayerList();
          this.requestRender();
          this.updateUiState();
        }
      }
    } catch (error) {
      if (!this.scheduleCompositeFatalRecovery(layer, error, `composite ${layer.name}`)) {
        this.removeCompositeRendererLayer(layer);
        this.setCompositeLayerError(layer, getErrorMessage(error));
        this.showError(getErrorMessage(error));
      }
    }
  }

  async renameLayer(layer) {
    if (!layer || isCompositeLayer(layer) || this.isRendererBusy()) return;
    const name = await this.renameLayerDialog.open(layer.name);
    if (!name || this.isRendererBusy() || !this.layers.includes(layer)) return;
    const previousAutoOutlineId = isGerberLayer(layer)
      ? this.findAutomaticBoardOutlineLayer()?.id ?? null
      : null;
    layer.name = name;
    if (
      isGerberLayer(layer) &&
      this.boardOutlineSelection === BOARD_OUTLINE_AUTO &&
      previousAutoOutlineId !== (this.findAutomaticBoardOutlineLayer()?.id ?? null)
    ) {
      if (!this.invalidateCompositeRendererDefinitions()) return;
      if (!this.clearAllInvertedLayerCaches()) return;
    }
    this.renderLayerList();
    this.syncBoardOutlineSelect();
    this.requestRender();
  }

  setCompositePresetState(layer, preset) {
    layer.visibleBitset = createCompositeLayerPresetBitset(layer, preset);
  }

  applyCompositePreset(layer, preset) {
    if (!isCompositeLayer(layer) || this.isRendererBusy()) return;
    this.clearSelectedCompositeAreaForLayer?.(layer);
    this.setCompositePresetState(layer, preset);
    if (hasRendererLayerId(layer.layerId)) {
      try {
        this.wasmProcessor.set_composite_visible_bits(
          layer.layerId,
          layer.visibleBitset,
        );
        this.refreshCompositeLayerBounds(layer);
      } catch (error) {
        if (!this.scheduleCompositeFatalRecovery(layer, error, `composite ${layer.name}`)) {
          this.removeCompositeRendererLayer(layer);
          this.setCompositeLayerError(layer, getErrorMessage(error));
        }
      }
    }
    this.requestRender();
    this.renderLayerList();
    this.updateUiState();
  }

  startCompositeSelection(
    layer,
    { createDialogState = null, cancelLayerState = null } = {},
  ) {
    if (!isCompositeLayer(layer) || this.isRendererBusy()) return false;
    const layerId = this.ensureCompositeRendererLayer(layer);
    if (!hasRendererLayerId(layerId)) {
      this.showError(layer.error || "Composite preview is unavailable.");
      return false;
    }
    const rulerWasActive = this.isRulerActive;
    if (rulerWasActive) {
      this.isRulerActive = false;
      this.resetRulerTouch();
      this.rulerStartPoint = null;
      this.rulerHoverPoint = null;
      this.updateRulerControls();
      this.renderMeasurements();
    }
    this.compositeSelection = {
      layer,
      // The authoritative layer bitset is immutable while this locked draft
      // is active, so cancellation can reuse it without a second 2 MiB copy.
      original: layer.visibleBitset,
      draft: layer.visibleBitset.slice(),
      lastCode: null,
      hoverFrame: null,
      pendingHoverPixel: null,
      lastPixelKey: null,
      previewStateKey: null,
      changedByteIndices: new Set(),
      bulkBitsetChanged: false,
      areaCodes: new Uint32Array(0),
      areaCodesScanned: false,
      areaScanError: null,
      areaScanTimer: null,
      areaScanKey: null,
      areaScanNextRow: 0,
      areaScanCodes: new Uint32Array(0),
      areaScanInProgress: false,
      areaScanSessionStarted: false,
      areaRenderLimit: 200,
      rulerWasActive,
      returnFocusLayerId: layer.id,
      createDialogState,
      cancelLayerState,
    };
    this.createCompositeSelectionBar();
    this.cancelLazyViewportRender();
    this.clearSelectedFeature({ refresh: false });
    this.renderLayerList();
    this.updateUiState();
    this.requestRender();
    requestAnimationFrame(() => {
      if (this.compositeSelectionPresets) {
        this.compositeSelectionPresets.scrollLeft = this.compositeSelectionPresets.scrollWidth;
      }
      this.compositeSelectionBar
        ?.querySelector("[data-composite-selection-done]")
        ?.focus({ preventScroll: true });
    });
    return true;
  }

  createCompositeSelectionBar() {
    this.disposeCompositeSelectionScroll?.();
    this.compositeSelectionBar?.remove();
    this.compositeSelectionPresets?.remove();
    const bar = document.createElement("div");
    bar.className = "composite-selection-bar";
    bar.setAttribute("role", "region");
    bar.setAttribute("aria-label", "Composite visible area selection");
    const presets = document.createElement("div");
    presets.className = "composite-selection-presets drag-scroll";
    presets.tabIndex = 0;
    presets.setAttribute("role", "toolbar");
    presets.setAttribute("aria-label", "Visible area presets");
    for (const [command, label] of [
      ["union", "Union"],
      ["intersection", "Intersection"],
      ["difference", "Difference"],
      ["none", "None"],
    ]) {
      const button = document.createElement("button");
      button.type = "button";
      button.className = "chip-button";
      button.dataset.compositeSelectionPreset = command;
      button.textContent = label;
      button.addEventListener("click", () =>
        this.applyCompositeSelectionPreset(command));
      presets.appendChild(button);
    }
    const divider = document.createElement("span");
    divider.className = "composite-selection-divider";
    divider.setAttribute("aria-hidden", "true");
    presets.appendChild(divider);
    const cancel = document.createElement("button");
    cancel.type = "button";
    cancel.className = "chip-button composite-selection-cancel";
    cancel.dataset.compositeSelectionCancel = "true";
    cancel.textContent = "Cancel";
    cancel.addEventListener("click", () => this.finishCompositeSelection(false));
    presets.appendChild(cancel);
    const done = document.createElement("button");
    done.type = "button";
    done.className = "chip-button tool-button primary composite-selection-done";
    done.dataset.compositeSelectionDone = "true";
    done.textContent = "Done";
    done.addEventListener("click", () => this.finishCompositeSelection(true));
    presets.appendChild(done);
    bar.appendChild(presets);
    this.canvasToolbar.appendChild(bar);
    this.disposeCompositeSelectionScroll = enableDragScroll(presets);
    this.compositeSelectionInfo.hidden = false;
    this.compositeSelectionInfo.textContent = "No area selected";
    this.compositeSelectionBar = bar;
    this.compositeSelectionNames = this.compositeSelectionInfo;
    this.compositeSelectionPresets = presets;
  }

  applyCompositeSelectionPreset(preset) {
    const selection = this.compositeSelection;
    if (!selection || this.isRecoveringWasmProcessor || this.isWebGlContextLost) {
      return false;
    }
    const next = preset === "none"
      ? new Uint8Array(selection.draft.byteLength)
      : createCompositeLayerPresetBitset(selection.layer, preset);
    try {
      this.wasmProcessor.set_composite_visible_bits(
        selection.layer.layerId,
        next,
      );
    } catch (error) {
      if (
        this.scheduleCompositeFatalRecovery(
          selection.layer,
          error,
          `composite selection ${selection.layer.name}`,
        )
      ) {
        return false;
      }
      this.addDiagnostic(
        "warning",
        "Composite preset update failed",
        getErrorMessage(error),
      );
      this.requestRender();
      return false;
    }

    selection.draft = next;
    selection.changedByteIndices.clear();
    selection.bulkBitsetChanged = !compositeBitsetsEqual(
      selection.original,
      next,
    );
    this.syncCompositeAreaCheckboxes();
    try {
      this.refreshCompositeLayerBounds(selection.layer);
    } catch (error) {
      if (
        this.scheduleCompositeFatalRecovery(
          selection.layer,
          error,
          `composite selection ${selection.layer.name}`,
        )
      ) {
        return false;
      }
      this.addDiagnostic(
        "warning",
        "Composite bounds update failed",
        getErrorMessage(error),
      );
    }
    this.requestRender();
    return true;
  }

  handleCompositeSelectionKeyDown(event) {
    if (!this.compositeSelection) return;
    if (event.key === "Escape") {
      event.preventDefault();
      this.finishCompositeSelection(false);
    } else if (event.key === "Enter") {
      if (
        event.target instanceof Element &&
        event.target.closest(
          ".composite-selection-presets button, .composite-area-item, .composite-area-more",
        )
      ) {
        return;
      }
      event.preventDefault();
      this.finishCompositeSelection(true);
    }
  }

  finishCompositeSelection(commit, { skipRenderer = false } = {}) {
    const selection = this.compositeSelection;
    if (!selection) return;
    if (selection.hoverFrame !== null) cancelAnimationFrame(selection.hoverFrame);
    this.cancelCompositeAreaScan(selection);
    let rebuildRendererLayer = false;
    let fatalCleanupError = null;
    try {
      if (commit) {
        selection.layer.visibleBitset = selection.draft;
      } else if (
        !selection.createDialogState &&
        !skipRenderer &&
        hasRendererLayerId(selection.layer.layerId) &&
        (selection.bulkBitsetChanged || selection.changedByteIndices.size > 0)
      ) {
        if (!selection.bulkBitsetChanged && selection.changedByteIndices.size === 1) {
          const [byteIndex] = selection.changedByteIndices;
          this.wasmProcessor.set_composite_visible_byte(
            selection.layer.layerId,
            byteIndex,
            selection.original[byteIndex],
          );
        } else {
          // Each byte update runs a fullscreen lookup pass. Once more than one
          // byte differs, one bulk upload and one lookup is cheaper than N
          // output passes, even for the largest 24-source LUT.
          this.wasmProcessor.set_composite_visible_bits(
            selection.layer.layerId,
            selection.original,
          );
        }
        this.refreshCompositeLayerBounds(selection.layer);
      }
      if (!skipRenderer) this.wasmProcessor.end_composite_selection?.();
    } catch (error) {
      if (isFatalWasmRuntimeError(error)) {
        fatalCleanupError = error;
      } else {
        rebuildRendererLayer = true;
        try {
          this.wasmProcessor.end_composite_selection?.();
        } catch (_cleanupError) {
          // Rebuilding the renderer layer below also clears selection ownership.
        }
      }
      this.addDiagnostic(
        "warning",
        "Composite selection cleanup failed",
        getErrorMessage(error),
      );
    }
    this.compositeSelection = null;
    if (selection.rulerWasActive) {
      this.isRulerActive = true;
      this.updateRulerControls();
    }
    if (fatalCleanupError) {
      selection.layer.layerId = null;
      selection.layer.rendererDefinitionKey = null;
      this.scheduleCompositeFatalRecovery(
        selection.layer,
        fatalCleanupError,
        `composite selection ${selection.layer.name}`,
      );
    } else if (rebuildRendererLayer) {
      const removed = this.removeCompositeRendererLayer(selection.layer);
      if (removed && selection.layer.visible) {
        this.ensureCompositeRendererLayer(selection.layer);
      }
    } else if (
      !skipRenderer &&
      !selection.layer.visible &&
      hasRendererLayerId(selection.layer.layerId)
    ) {
      this.releaseHiddenCompositeRendererCache(selection.layer);
    }
    let resumeCreateState = null;
    if (selection.createDialogState) {
      resumeCreateState = commit
        ? {
            ...selection.createDialogState,
            name: selection.layer.name,
            sourceIds: [...selection.layer.sourceIds],
            slotSourceIds: [...selection.layer.slotSourceIds],
            visibleBitset: selection.draft,
            presetCommand: "custom",
            requiresAreaMode: false,
          }
        : selection.createDialogState;
      if (!skipRenderer) this.removeCompositeRendererLayer(selection.layer);
    } else if (!commit && selection.cancelLayerState) {
      this.restoreCompositeLayerState(selection.layer, selection.cancelLayerState, {
        skipRenderer,
      });
    }
    this.compositeSelectionBar?.remove();
    this.disposeCompositeSelectionScroll?.();
    this.disposeCompositeSelectionScroll = null;
    this.compositeSelectionBar = null;
    if (this.compositeSelectionInfo) {
      this.compositeSelectionInfo.hidden = true;
      this.compositeSelectionInfo.textContent = "";
    }
    this.compositeSelectionNames = null;
    this.compositeSelectionPresets?.remove();
    this.compositeSelectionPresets = null;
    this.renderLayerList();
    this.updateUiState();
    this.requestRender();
    if (resumeCreateState && !skipRenderer) {
      void this.createCompositeLayer(resumeCreateState);
    } else {
      this.focusLayerActionButton(selection.returnFocusLayerId);
    }
  }

  restoreCompositeLayerState(layer, state, { skipRenderer = false } = {}) {
    if (!isCompositeLayer(layer) || !state) return false;
    const rendererRemoved = skipRenderer
      ? true
      : this.removeCompositeRendererLayer(layer);
    layer.name = state.name;
    layer.sourceIds = [...state.sourceIds];
    layer.slotSourceIds = [...state.slotSourceIds];
    layer.visibleBitset = state.visibleBitset;
    layer.bounds = state.bounds ? { ...state.bounds } : null;
    layer.renderBounds = state.renderBounds ? { ...state.renderBounds } : null;
    layer.error = state.error ?? null;
    layer.reportedError = state.reportedError ?? null;
    layer.renderError = state.renderError ?? null;
    layer.outlineFallbackForKey = state.outlineFallbackForKey ?? null;
    layer.outlineFallbackWarningKey = state.outlineFallbackWarningKey ?? null;
    layer.layerId = null;
    layer.rendererDefinitionKey = null;
    this.clearSelectedCompositeAreaForLayer?.(layer);
    if (!skipRenderer && rendererRemoved && layer.visible) {
      this.ensureCompositeRendererLayer(layer);
    }
    return rendererRemoved;
  }

  getCompositeCanvasPixel(clientX, clientY) {
    const rect = this.canvas.getBoundingClientRect();
    if (
      rect.width <= 0 ||
      rect.height <= 0 ||
      clientX < rect.left ||
      clientX >= rect.right ||
      clientY < rect.top ||
      clientY >= rect.bottom
    ) {
      return null;
    }
    return {
      x: Math.min(
        this.canvas.width - 1,
        Math.max(0, Math.floor(((clientX - rect.left) / rect.width) * this.canvas.width)),
      ),
      y: Math.min(
        this.canvas.height - 1,
        Math.max(
          0,
          this.canvas.height -
            1 -
            Math.floor(((clientY - rect.top) / rect.height) * this.canvas.height),
        ),
      ),
    };
  }

  readCompositeCodeAtClient(clientX, clientY) {
    const selection = this.compositeSelection;
    const pixel = this.getCompositeCanvasPixel(clientX, clientY);
    if (!selection || !pixel) return -1;
    try {
      if (!this.ensureCompositeSelectionPreviewCurrent()) return -1;
      if (this.compositeSelection !== selection) return -1;
      return Number(
        this.wasmProcessor.pick_composite_code(
          selection.layer.layerId,
          pixel.x,
          pixel.y,
        ),
      );
    } catch (error) {
      if (
        this.scheduleCompositeFatalRecovery(
          selection.layer,
          error,
          `composite selection ${selection.layer.name}`,
        )
      ) {
        return -1;
      }
      this.addDiagnostic(
        "warning",
        "Composite area read failed",
        getErrorMessage(error),
      );
      return -1;
    }
  }

  renderCompositeSelectionPreview() {
    const selection = this.compositeSelection;
    if (!selection) return false;
    try {
      const layerId = this.ensureCompositeRendererLayer(selection.layer);
      if (!hasRendererLayerId(layerId)) {
        throw new Error(selection.layer.error || "Composite preview is unavailable");
      }
      this.wasmProcessor.render_composite_selection(
        layerId,
        this.getViewScaleX(),
        this.getViewScaleY(),
        this.camera.offsetX,
        this.camera.offsetY,
      );
      const nextPreviewStateKey = this.getCompositeSelectionPreviewStateKey(
        selection.layer,
      );
      const shouldScanAreas =
        !selection.areaCodesScanned ||
        selection.previewStateKey !== nextPreviewStateKey;
      selection.previewStateKey = nextPreviewStateKey;
      if (
        shouldScanAreas &&
        selection.areaScanKey !== nextPreviewStateKey
      ) {
        this.scheduleCompositeAreaScan(selection);
      }
      return true;
    } catch (error) {
      this.handleCompositeSelectionPreviewFailure(selection, error);
      return false;
    }
  }

  handleCompositeSelectionPreviewFailure(selection, error) {
    if (!selection || this.compositeSelection !== selection) return;
    const layer = selection.layer;
    const message = getErrorMessage(error);
    if (
      this.scheduleCompositeFatalRecovery(
        layer,
        error,
        `composite selection ${layer.name}`,
      )
    ) {
      return;
    }
    this.finishCompositeSelection(false);
    this.removeCompositeRendererLayer(layer);
    this.setCompositeLayerError(layer, message);
    this.showError(`Composite preview failed: ${message}`);
    this.renderLayerList();
    this.updateUiState();
    this.requestRender();
  }

  scheduleCompositeAreaScan(selection) {
    if (!selection || this.compositeSelection !== selection) return;
    this.cancelCompositeAreaScan(selection);
    selection.areaScanKey = selection.previewStateKey;
    selection.areaScanNextRow = 0;
    selection.areaScanCodes = new Uint32Array(0);
    selection.areaScanInProgress = true;
    selection.areaScanError = null;
    if (!selection.areaCodesScanned) this.renderCompositeAreaList();
    selection.areaScanTimer = setTimeout(() => {
      selection.areaScanTimer = null;
      this.scanCompositeSelectionAreas(selection);
    }, selection.areaCodesScanned ? 140 : 0);
  }

  scanCompositeSelectionAreas(selection) {
    if (!selection || this.compositeSelection !== selection) return false;
    if (
      selection.areaScanKey !== selection.previewStateKey ||
      selection.previewStateKey !==
        this.getCompositeSelectionPreviewStateKey(selection.layer)
    ) {
      this.cancelCompositeAreaScan(selection, { refresh: true });
      return false;
    }
    try {
      const scanHeight = this.canvas.height;
      if (scanHeight <= 0) {
        selection.areaCodesScanned = true;
        selection.areaScanInProgress = false;
        selection.areaScanError = null;
        this.renderCompositeAreaList();
        return true;
      }
      const supportsBands =
        typeof this.wasmProcessor?.get_composite_area_codes_band === "function";
      const supportsScanSession =
        typeof this.wasmProcessor?.begin_composite_area_scan === "function" &&
        typeof this.wasmProcessor?.scan_composite_area_band === "function" &&
        typeof this.wasmProcessor?.finish_composite_area_scan === "function";
      if (
        !supportsScanSession &&
        !supportsBands &&
        typeof this.wasmProcessor?.get_composite_area_codes !== "function"
      ) {
        throw new TypeError("Composite area scan API is unavailable");
      }
      const bandRows = Math.min(128, scanHeight - selection.areaScanNextRow);
      if (supportsScanSession && !selection.areaScanSessionStarted) {
        this.wasmProcessor.begin_composite_area_scan(selection.layer.layerId);
        selection.areaScanSessionStarted = true;
      }
      const discovered = supportsScanSession
        ? (this.wasmProcessor.scan_composite_area_band(
            selection.layer.layerId,
            selection.areaScanNextRow,
            bandRows,
          ), null)
        : supportsBands
          ? this.wasmProcessor.get_composite_area_codes_band(
            selection.layer.layerId,
            selection.areaScanNextRow,
            bandRows,
          )
          : this.wasmProcessor.get_composite_area_codes(
              selection.layer.layerId,
            );
      if (discovered !== null && !(discovered instanceof Uint32Array)) {
        throw new TypeError("Composite area scan did not return a Uint32Array");
      }
      if (discovered !== null) {
        selection.areaScanCodes = mergeCompositeAreaCodes(
          selection.areaScanCodes,
          discovered,
        );
      }
      selection.areaScanNextRow = supportsScanSession || supportsBands
        ? selection.areaScanNextRow + bandRows
        : scanHeight;
      if (selection.areaScanNextRow < scanHeight) {
        selection.areaScanTimer = setTimeout(() => {
          selection.areaScanTimer = null;
          this.scanCompositeSelectionAreas(selection);
        }, 0);
        return true;
      }

      const completedCodes = supportsScanSession
        ? this.wasmProcessor.finish_composite_area_scan(
            selection.layer.layerId,
          )
        : selection.areaScanCodes;
      selection.areaScanSessionStarted = false;
      if (!(completedCodes instanceof Uint32Array)) {
        throw new TypeError("Composite area scan did not return a Uint32Array");
      }
      // The list describes the current preview viewport. Replace it
      // atomically so pan/zoom does not retain stale rows (or grow a
      // session-long union of every viewport the user has visited).
      selection.areaCodes = completedCodes;
      selection.areaScanCodes = new Uint32Array(0);
      selection.areaCodesScanned = true;
      selection.areaScanInProgress = false;
      selection.areaScanError = null;
      this.renderCompositeAreaList();
      return true;
    } catch (error) {
      if (
        this.scheduleCompositeFatalRecovery(
          selection.layer,
          error,
          `composite area list ${selection.layer.name}`,
        )
      ) {
        return false;
      }
      selection.areaCodesScanned = true;
      selection.areaScanInProgress = false;
      this.cancelCompositeAreaScanSession(selection);
      selection.areaScanCodes = new Uint32Array(0);
      selection.areaScanError = getErrorMessage(error);
      this.addDiagnostic(
        "warning",
        "Composite area list failed",
        selection.areaScanError,
      );
      this.renderCompositeAreaList();
      return false;
    }
  }

  cancelCompositeAreaScan(selection, { refresh = false } = {}) {
    if (!selection) return;
    if (selection.areaScanTimer !== null) {
      clearTimeout(selection.areaScanTimer);
    }
    selection.areaScanTimer = null;
    this.cancelCompositeAreaScanSession(selection);
    selection.areaScanKey = null;
    selection.areaScanNextRow = 0;
    selection.areaScanCodes = new Uint32Array(0);
    selection.areaScanInProgress = false;
    if (refresh && this.compositeSelection === selection) {
      this.renderCompositeAreaList();
    }
  }

  cancelCompositeAreaScanSession(selection) {
    if (!selection?.areaScanSessionStarted) return;
    selection.areaScanSessionStarted = false;
    try {
      this.wasmProcessor?.cancel_composite_area_scan?.(
        selection.layer.layerId,
      );
    } catch (_error) {
      // Context loss or renderer recovery drops the scan state with the
      // processor. The JS accumulator is cleared by the caller either way.
    }
  }

  getCompositeSelectionPreviewStateKey(layer) {
    return [
      layer.layerId,
      layer.rendererDefinitionKey,
      this.canvas.width,
      this.canvas.height,
      this.getViewScaleX(),
      this.getViewScaleY(),
      this.camera.offsetX,
      this.camera.offsetY,
    ].join("|");
  }

  ensureCompositeSelectionPreviewCurrent() {
    const selection = this.compositeSelection;
    if (!selection) return false;
    const expectedKey = this.getCompositeSelectionPreviewStateKey(selection.layer);
    if (selection.previewStateKey === expectedKey) return true;
    return this.renderCompositeSelectionPreview();
  }

  updateCompositeSelectionInfo(code) {
    const selection = this.compositeSelection;
    if (!selection || code < 0) {
      if (this.compositeSelectionNames) this.compositeSelectionNames.textContent = "Outside outline";
      return;
    }
    selection.lastCode = code;
    this.compositeSelectionNames.textContent = this.getCompositeAreaLabel(code);
  }

  getCompositeAreaLabel(code) {
    const selection = this.compositeSelection;
    if (!selection || code < 0) return "Outside outline";
    const slots = getCompositeSourceSlots(selection.layer);
    const sources = selection.layer.sourceIds
      .map((sourceId, index) => ({
        source: this.layers.find((layer) => layer.id === sourceId),
        index,
      }))
      .filter(({ source }) => Boolean(source));
    const nameCounts = new Map();
    for (const { source } of sources) {
      const key = source.name.trim().toLowerCase();
      nameCounts.set(key, (nameCounts.get(key) ?? 0) + 1);
    }
    const names = sources
      .filter(({ index }) => (code & 2 ** slots[index]) !== 0)
      .map(({ source }) => {
        const key = source.name.trim().toLowerCase();
        if ((nameCounts.get(key) ?? 0) <= 1) return source.name;
        const provenance = String(source.sourceName ?? "")
          .split(/[\\/]/)
          .filter(Boolean)
          .at(-1);
        return `${source.name} — ${provenance || "source"} (${source.id})`;
      });
    return names.length
      ? names.join(", ")
      : "No source layers";
  }

  renderCompositeAreaList() {
    const selection = this.compositeSelection;
    if (!selection) return;
    const focusedAreaCode = document.activeElement instanceof HTMLInputElement
      ? document.activeElement.dataset.compositeAreaCode ?? null
      : null;
    const focusedShowMore = document.activeElement instanceof HTMLButtonElement &&
      document.activeElement.dataset.compositeAreaMore === "true";
    if (focusedAreaCode !== null) {
      const focusedIndex = selection.areaCodes.indexOf(Number(focusedAreaCode));
      if (focusedIndex >= 0) {
        selection.areaRenderLimit = Math.max(
          selection.areaRenderLimit,
          focusedIndex + 1,
        );
      }
    }
    clearLayerListView(this.layerList);
    this.layerList.classList.remove("is-locked");

    const heading = document.createElement("li");
    heading.className = "layer-group-heading composite-area-heading";
    const title = document.createElement("h3");
    title.textContent = "Coverage Areas";
    const count = document.createElement("span");
    count.textContent = !selection.areaCodesScanned || selection.areaScanInProgress
      ? selection.areaCodes.length > 0
        ? `${selection.areaCodes.length} · Scanning…`
        : "Scanning…"
      : `${selection.areaCodes.length}`;
    heading.append(title, count);
    this.layerList.appendChild(heading);

    if (selection.areaScanError) {
      const errorItem = document.createElement("li");
      errorItem.className = "composite-area-empty layer-item-error";
      errorItem.textContent = "Coverage areas are unavailable.";
      errorItem.title = selection.areaScanError;
      this.layerList.appendChild(errorItem);
      return;
    }
    if (!selection.areaCodesScanned ||
        (selection.areaScanInProgress && selection.areaCodes.length === 0)) {
      const scanning = document.createElement("li");
      scanning.className = "composite-area-empty";
      scanning.textContent = "Scanning coverage combinations in the current view…";
      this.layerList.appendChild(scanning);
      return;
    }
    if (selection.areaCodes.length === 0) {
      const empty = document.createElement("li");
      empty.className = "composite-area-empty";
      empty.textContent = "No coverage areas in the current view.";
      this.layerList.appendChild(empty);
      return;
    }

    const displayedCount = Math.min(
      selection.areaRenderLimit,
      selection.areaCodes.length,
    );
    for (let index = 0; index < displayedCount; index += 1) {
      const code = selection.areaCodes[index];
      const item = document.createElement("li");
      item.className = "composite-area-item";
      const label = document.createElement("label");
      const checkbox = document.createElement("input");
      checkbox.type = "checkbox";
      checkbox.dataset.compositeAreaCode = String(code);
      checkbox.checked = getCompositeAreaVisible(selection.draft, code);
      const areaLabel = this.getCompositeAreaLabel(code);
      checkbox.setAttribute("aria-label", `${areaLabel} visibility`);
      checkbox.addEventListener("change", () => {
        if (!this.setCompositeAreaVisibility(code, checkbox.checked)) {
          checkbox.checked = getCompositeAreaVisible(selection.draft, code);
        }
      });
      const swatch = document.createElement("span");
      swatch.className = "composite-area-swatch";
      swatch.style.background = compositeAreaPseudoColor(code);
      const name = document.createElement("span");
      name.className = "composite-area-name";
      name.textContent = areaLabel;
      name.title = areaLabel;
      label.append(checkbox, swatch, name);
      item.appendChild(label);
      this.layerList.appendChild(item);
    }

    if (displayedCount < selection.areaCodes.length) {
      const moreItem = document.createElement("li");
      moreItem.className = "composite-area-more";
      const more = document.createElement("button");
      more.type = "button";
      more.className = "chip-button";
      more.dataset.compositeAreaMore = "true";
      more.textContent = `Show more (${displayedCount} / ${selection.areaCodes.length})`;
      more.addEventListener("click", () => {
        selection.areaRenderLimit += 200;
        this.renderCompositeAreaList();
      });
      moreItem.appendChild(more);
      this.layerList.appendChild(moreItem);
    }

    if (focusedAreaCode !== null) {
      const sameArea = this.layerList.querySelector(
        `[data-composite-area-code="${focusedAreaCode}"]`,
      );
      const fallbackArea = this.layerList.querySelector(
        "[data-composite-area-code]",
      );
      if (sameArea instanceof HTMLInputElement) {
        sameArea.focus({ preventScroll: true });
      } else if (fallbackArea instanceof HTMLInputElement) {
        fallbackArea.focus({ preventScroll: true });
      } else {
        this.compositeSelectionBar
          ?.querySelector("[data-composite-selection-done]")
          ?.focus({ preventScroll: true });
      }
    } else if (focusedShowMore) {
      const nextShowMore = this.layerList.querySelector(
        '[data-composite-area-more="true"]',
      );
      if (nextShowMore instanceof HTMLButtonElement) {
        nextShowMore.focus({ preventScroll: true });
      } else {
        const checkboxes = this.layerList.querySelectorAll(
          "[data-composite-area-code]",
        );
        checkboxes.item(checkboxes.length - 1)?.focus({ preventScroll: true });
      }
    }
  }

  syncCompositeAreaCheckboxes(code = null) {
    const selection = this.compositeSelection;
    if (!selection) return;
    const selector = code === null
      ? "[data-composite-area-code]"
      : `[data-composite-area-code="${code}"]`;
    for (const checkbox of this.layerList.querySelectorAll(selector)) {
      const areaCode = Number(checkbox.dataset.compositeAreaCode);
      checkbox.checked = getCompositeAreaVisible(selection.draft, areaCode);
    }
  }

  setCompositeAreaVisibility(code, nextVisible) {
    const selection = this.compositeSelection;
    if (!selection || !Number.isInteger(code) || code < 0) return false;
    if (getCompositeAreaVisible(selection.draft, code) === nextVisible) {
      this.updateCompositeSelectionInfo(code);
      return true;
    }
    const oldByte = selection.draft[code >> 3];
    const byteIndex = setCompositeAreaVisible(selection.draft, code, nextVisible);
    try {
      this.wasmProcessor.set_composite_visible_byte(
        selection.layer.layerId,
        byteIndex,
        selection.draft[byteIndex],
      );
      if (!selection.bulkBitsetChanged) {
        if (selection.draft[byteIndex] === selection.original[byteIndex]) {
          selection.changedByteIndices.delete(byteIndex);
        } else {
          selection.changedByteIndices.add(byteIndex);
        }
      }
    } catch (error) {
      selection.draft[byteIndex] = oldByte;
      selection.previewStateKey = null;
      if (
        this.scheduleCompositeFatalRecovery(
          selection.layer,
          error,
          `composite selection ${selection.layer.name}`,
        )
      ) {
        return false;
      }
      this.addDiagnostic(
        "warning",
        "Composite area update failed",
        getErrorMessage(error),
      );
      this.requestRender();
      return false;
    }
    try {
      this.refreshCompositeLayerBounds(selection.layer);
    } catch (error) {
      if (
        this.scheduleCompositeFatalRecovery(
          selection.layer,
          error,
          `composite selection ${selection.layer.name}`,
        )
      ) {
        return false;
      }
      this.addDiagnostic(
        "warning",
        "Composite bounds update failed",
        getErrorMessage(error),
      );
    }
    this.updateCompositeSelectionInfo(code);
    this.syncCompositeAreaCheckboxes(code);
    this.requestRender();
    return true;
  }

  toggleCompositeAreaAtClient(clientX, clientY) {
    const selection = this.compositeSelection;
    if (!selection) return false;
    const code = this.readCompositeCodeAtClient(clientX, clientY);
    if (code < 0) return false;
    const nextVisible = !getCompositeAreaVisible(selection.draft, code);
    return this.setCompositeAreaVisibility(code, nextVisible);
  }

  scheduleCompositeHover(clientX, clientY) {
    const selection = this.compositeSelection;
    if (!selection || this.isPanning) return;
    const pixel = this.getCompositeCanvasPixel(clientX, clientY);
    if (!pixel) return;
    const key = `${pixel.x}:${pixel.y}`;
    if (selection.lastPixelKey === key) return;
    selection.pendingHoverPixel = pixel;
    if (selection.hoverFrame !== null) return;
    selection.hoverFrame = requestAnimationFrame(() => {
      selection.hoverFrame = null;
      const pendingPixel = selection.pendingHoverPixel;
      selection.pendingHoverPixel = null;
      if (!pendingPixel || this.compositeSelection !== selection) return;
      const pendingKey = `${pendingPixel.x}:${pendingPixel.y}`;
      try {
        if (!this.ensureCompositeSelectionPreviewCurrent()) return;
        if (this.compositeSelection !== selection) return;
        this.updateCompositeSelectionInfo(
          this.wasmProcessor.pick_composite_code(
            selection.layer.layerId,
            pendingPixel.x,
            pendingPixel.y,
          ),
        );
        selection.lastPixelKey = pendingKey;
      } catch (error) {
        selection.lastPixelKey = null;
        if (
          !this.scheduleCompositeFatalRecovery(
            selection.layer,
            error,
            `composite selection ${selection.layer.name}`,
          )
        ) {
          // Preview may be rebuilding after a camera update; the next move retries.
        }
      }
    });
  }

  updateLayerAlphaOverride(layerId, alpha) {
    if (this.compositeSelection) return;
    const layer = this.layers.find((l) => l.id === layerId);
    if (!layer || isDrillLayer(layer)) return;

    layer.alpha = normalizeOptionalLayerAlpha(alpha);
    this.requestRender();
    this.updateUiState();
  }

  updateLayerAlpha(layerId, alpha) {
    if (this.compositeSelection) return;
    const layer = this.layers.find((l) => l.id === layerId);
    if (!layer || isDrillLayer(layer)) return;

    layer.alpha = clampAlpha(alpha);
    this.requestRender();
  }

  updateLayerInverted(layer, inverted) {
    if (this.compositeSelection) return;
    if (!layer || isDrillLayer(layer)) return;

    if (isCompositeLayer(layer)) {
      const previousInverted = Boolean(layer.inverted);
      const nextInverted = Boolean(inverted);
      if (previousInverted === nextInverted) return;
      if (nextInverted && !this.getCompositeOutlineSource(layer)) {
        const message = "Composite inversion needs a board outline or finite fallback bounds.";
        this.addDiagnostic("warning", `Cannot invert ${layer.name}`, message);
        this.showError(message);
        this.syncLayerContextMenuState(layer);
        return;
      }
      if (hasRendererLayerId(layer.layerId)) {
        try {
          this.wasmProcessor.set_composite_inverted(layer.layerId, nextInverted);
          layer.inverted = nextInverted;
          this.refreshCompositeLayerBounds(layer);
        } catch (error) {
          layer.inverted = previousInverted;
          if (this.scheduleCompositeFatalRecovery(layer, error, `composite ${layer.name}`)) {
            return;
          }
          let restored = false;
          try {
            this.wasmProcessor.set_composite_inverted(
              layer.layerId,
              previousInverted,
            );
            this.refreshCompositeLayerBounds(layer);
            restored = true;
          } catch (rollbackError) {
            if (
              this.scheduleCompositeFatalRecovery(
                layer,
                rollbackError,
                `composite ${layer.name} inversion rollback`,
              )
            ) {
              return;
            }
            if (this.removeCompositeRendererLayer(layer)) {
              restored = !layer.visible || hasRendererLayerId(
                this.ensureCompositeRendererLayer(layer),
              );
            }
          }
          if (!restored) {
            this.setCompositeLayerError(layer, getErrorMessage(error));
          }
          this.showError(getErrorMessage(error));
        }
      } else {
        layer.inverted = nextInverted;
      }
      this.clearSelectedCompositeAreaForLayer?.(layer);
      this.renderLayerList();
      this.requestRender();
      this.updateUiState();
      return;
    }
    layer.inverted = Boolean(inverted);
    if (!this.removeInvertedLayerCache(layer)) return;
    this.renderLayerList();
    this.requestRender();
    this.updateUiState();
  }

  updateGlobalAlpha(alpha) {
    if (this.compositeSelection) return;
    this.globalAlpha = clampAlpha(alpha);
    refreshLayerListInheritedAlpha(this.layerList);
    this.requestRender();
  }

  async deleteLayer(layerId) {
    if (this.compositeSelection) return;
    const index = this.layers.findIndex((l) => l.id === layerId);
    if (index !== -1) {
      const layer = this.layers[index];
      const previousAutoOutlineId = this.findAutomaticBoardOutlineLayer()?.id ?? null;
      const dependents = isGerberLayer(layer)
        ? this.layers.filter((candidate) => {
            if (!isCompositeLayer(candidate)) return false;
            if (candidate.sourceIds.includes(layer.id)) return true;
            return this.getCompositeOutlineSource(candidate)?.outline?.id === layer.id;
          })
        : [];
      if (
        dependents.length > 0 &&
        !window.confirm(
          `Delete ${layer.name} and ${dependents.length} dependent composite layer${dependents.length === 1 ? "" : "s"}?`,
        )
      ) {
        return;
      }

      try {
        // Explicitly remove JS-resolved dependents first. Their stored Rust
        // outline can be stale while hidden, so source-side cascade alone is
        // not authoritative for the current outline selection.
        for (const dependent of dependents) {
          if (!this.removeCompositeRendererLayer(dependent)) return;
        }
        if (this.wasmProcessor) {
          this.removeWasmLayerRecord(layer);
        }
        for (const dependent of dependents) {
          const dependentIndex = this.layers.indexOf(dependent);
          if (dependentIndex >= 0) this.layers.splice(dependentIndex, 1);
        }
        if (!isDrillLayer(layer) && this.interactionProcessor) {
          this.invalidateFeaturePickingAfterLayerSetChange(
            `${layer.name} was removed; rebuild the document to enable feature picking again.`,
          );
        }

        // remove from JS array only if WASM removal succeeded
        const currentIndex = this.layers.indexOf(layer);
        if (currentIndex >= 0) this.layers.splice(currentIndex, 1);
        if (
          this.selectedFeature?.layerId === this.getLayerInteractionLayerId(layer)
        ) {
          this.clearSelectedFeature({ refresh: false });
        }
        if (this.layers.length === 0) {
          this.fitViewZoom = null;
        }
        if (
          isGerberLayer(layer) &&
          !this.invalidateCompositeDefinitionsForGerberSetChange(previousAutoOutlineId)
        ) {
          return;
        }
        if (!this.clearAllInvertedLayerCaches()) return;
      } catch (error) {
        console.error(`[Layer] Failed to remove layer ${layer.name}:`, error);
        this.scheduleAuthoritativeRendererRecovery(
          layer,
          error,
          `layer ${layer.name} removal`,
        );
        return;
      }
    }

    this.renderLayerList();
    this.requestRender();
    this.updateUiState();
  }

  invalidateFeaturePickingAfterLayerSetChange(detail) {
    this.featurePickingAvailable = false;
    this.disposeInteractionProcessor();
    this.clearSelectedFeature({ refresh: false });
    this.addDiagnostic("warning", "Feature picking cleared", detail);
  }

  removeWasmLayerRecord(layer) {
    if (!this.wasmProcessor || !layer) return;

    const layerIds = isDrillLayer(layer)
      ? [layer.outlineLayerId, layer.fillLayerId]
      : isCompositeLayer(layer)
        ? [layer.layerId]
      : [layer.layerId, layer.invertedLayerId];

    for (const layerId of layerIds) {
      if (layerId !== undefined && layerId !== null) {
        this.wasmProcessor.remove_layer(layerId);
      }
    }
  }

  clearAllLayers() {
    if (this.isRendererBusy()) return;
    try {
      // remove all layers from WASM processor
      if (this.wasmProcessor) {
        this.wasmProcessor.clear();
      }
      this.disposeInteractionProcessor();

      this.layers = [];
      this.clearSelectedFeature({ refresh: false });
      this.wasmMemoryExhausted = false;
      this.featurePickingAvailable = this.interactionsEnabled;
      this.nextColorIndex = 0;
      this.nextLayerDomId = 0;
      this.nextCompositeNumber = 1;
      this.fitViewZoom = null;
      this.renderLayerList();
      this.requestRender();
      this.updateUiState();
    } catch (error) {
      console.error("[Layer] Failed to clear all layers:", error);
      this.addDiagnostic("error", "Clear failed", error.message);
      this.scheduleAuthoritativeRendererRecovery(null, error, "Clear All");
    }
  }

  selectAllLayerCheckboxes() {
    if (this.isRendererBusy()) return;
    const changedLayers = [];
    this.layers.forEach((layer) => {
      const wasVisible = layer.visible;
      layer.visible = true;
      if (wasVisible !== layer.visible) {
        changedLayers.push(layer);
      }
    });
    if (!this.handleCompositeVisibilityDependencyChanges(changedLayers)) return;
    this.renderLayerList();
    this.requestRender();
    this.updateUiState();
  }

  selectLayersByFilter(kind) {
    if (this.isRendererBusy()) return;
    const changedLayers = [];
    this.layers.forEach((layer) => {
      if (!isDrillLayer(layer)) {
        const wasVisible = layer.visible;
        layer.visible = this.layerFilterStore.matches(layer, kind);
        if (wasVisible !== layer.visible) {
          changedLayers.push(layer);
        }
      }
    });
    if (!this.handleCompositeVisibilityDependencyChanges(changedLayers)) return;
    this.clearSelectedFeatureIfUnavailable();
    this.renderLayerList();
    this.requestRender();
    this.updateUiState();
  }

  unselectAllLayerCheckboxes() {
    if (this.isRendererBusy()) return;
    const changedLayers = [];
    this.layers.forEach((layer) => {
      const wasVisible = layer.visible;
      layer.visible = false;
      if (wasVisible !== layer.visible) {
        changedLayers.push(layer);
      }
    });
    if (!this.handleCompositeVisibilityDependencyChanges(changedLayers)) return;
    this.clearSelectedFeature();
    this.renderLayerList();
    this.requestRender();
    this.updateUiState();
  }

  handleLayerDragStart(event, layerId) {
    if (this.isRendererBusy()) {
      event.preventDefault();
      return;
    }
    if (
      event.target instanceof Element &&
      event.target.closest("input, button, select")
    ) {
      event.preventDefault();
      return;
    }

    this.draggedLayerId = layerId;
    this.layerDropIndex = null;
    this.dropZone.classList.remove("drag-active");
    if (event.dataTransfer) {
      event.dataTransfer.effectAllowed = "move";
      event.dataTransfer.setData("text/plain", layerId);
    }
    event.currentTarget.classList.add("dragging");
  }

  handleLayerDragEnd(event) {
    event.currentTarget.classList.remove("dragging");
    this.draggedLayerId = null;
    this.layerDropIndex = null;
    this.dropZone.classList.remove("drag-active");
    this.clearLayerDropIndicator();
  }

  handleLayerListDragOver(event) {
    if (this.isRendererBusy()) {
      this.cancelLayerReorderGesture();
      return;
    }
    if (!this.draggedLayerId) return;

    const placement = this.getLayerDropPlacement(event.clientY);
    if (!placement) return;

    event.preventDefault();
    event.stopPropagation();
    if (event.dataTransfer) {
      event.dataTransfer.dropEffect = "move";
    }
    this.layerDropIndex = placement.dropIndex;
    this.clearLayerDropIndicator();
    placement.item.classList.add(
      placement.position === "after" ? "drop-after" : "drop-before",
    );
  }

  handleLayerDrop(event) {
    if (this.isRendererBusy()) {
      this.cancelLayerReorderGesture();
      return;
    }
    if (!this.draggedLayerId || this.layerDropIndex === null) return;

    event.preventDefault();
    event.stopPropagation();
    this.reorderGerberLayer(this.draggedLayerId, this.layerDropIndex);
    this.draggedLayerId = null;
    this.layerDropIndex = null;
    this.clearLayerDropIndicator();
  }

  reorderGerberLayer(layerId, dropIndex) {
    if (this.isRendererBusy()) return false;
    const targetLayer = this.layers.find((layer) => layer.id === layerId);
    if (!targetLayer || isDrillLayer(targetLayer)) return false;
    const sameGroup = isCompositeLayer(targetLayer)
      ? (layer) => isCompositeLayer(layer)
      : (layer) => !isDrillLayer(layer) && !isCompositeLayer(layer);
    const groupLayers = this.layers.filter(sameGroup);
    const fromIndex = groupLayers.findIndex(
      (layer) => layer.id === layerId,
    );
    if (fromIndex === -1) return false;

    let toIndex = Math.min(groupLayers.length, Math.max(0, dropIndex));
    if (fromIndex < toIndex) {
      toIndex -= 1;
    }

    if (fromIndex !== toIndex) {
      const previousAutoOutlineId = this.findAutomaticBoardOutlineLayer()?.id ?? null;
      const previousRects = this.captureLayerItemRects();
      const [layer] = groupLayers.splice(fromIndex, 1);
      groupLayers.splice(toIndex, 0, layer);
      let groupIndex = 0;
      this.layers = this.layers.map((candidate) =>
        sameGroup(candidate) ? groupLayers[groupIndex++] : candidate);
      if (
        this.boardOutlineSelection === BOARD_OUTLINE_AUTO &&
        previousAutoOutlineId !== (this.findAutomaticBoardOutlineLayer()?.id ?? null)
      ) {
        if (!this.invalidateCompositeRendererDefinitions()) return false;
        if (!this.clearAllInvertedLayerCaches()) return false;
      }
      this.renderLayerList();
      this.animateLayerReorder(previousRects);
      this.requestRender();
      this.updateUiState();
    }

    return fromIndex !== toIndex;
  }

  captureLayerItemRects() {
    const rects = new Map();
    for (const item of this.layerList.querySelectorAll(".layer-item[data-layer-id]")) {
      rects.set(item.dataset.layerId, item.getBoundingClientRect());
    }
    return rects;
  }

  animateLayerReorder(previousRects) {
    if (
      !previousRects?.size ||
      window.matchMedia?.("(prefers-reduced-motion: reduce)").matches
    ) {
      return;
    }

    for (const item of this.layerList.querySelectorAll(".layer-item[data-layer-id]")) {
      const previousRect = previousRects.get(item.dataset.layerId);
      if (!previousRect) continue;

      const currentRect = item.getBoundingClientRect();
      const deltaX = previousRect.left - currentRect.left;
      const deltaY = previousRect.top - currentRect.top;
      if (Math.abs(deltaX) < 0.5 && Math.abs(deltaY) < 0.5) continue;

      item.animate(
        [
          { transform: `translate(${deltaX}px, ${deltaY}px)` },
          { transform: "translate(0, 0)" },
        ],
        {
          duration: LAYER_REORDER_ANIMATION_MS,
          easing: "cubic-bezier(0.2, 0, 0, 1)",
        },
      );
    }
  }

  getLayerDropPlacement(clientY) {
    const draggedLayer = this.layers.find(
      (layer) => layer.id === this.draggedLayerId,
    );
    if (!draggedLayer || isDrillLayer(draggedLayer)) return null;
    const layerGroup = isCompositeLayer(draggedLayer) ? "composite" : "gerber";
    const items = Array.from(
      this.layerList.querySelectorAll('.layer-item[draggable="true"][data-layer-id]'),
    ).filter((item) => item.dataset.layerGroup === layerGroup);
    if (items.length === 0) return null;

    for (const item of items) {
      const rect = item.getBoundingClientRect();
      const index = Number(item.dataset.layerIndex);
      if (clientY < rect.top + rect.height / 2) {
        return { item, dropIndex: index, position: "before" };
      }

      if (clientY < rect.bottom) {
        return { item, dropIndex: index + 1, position: "after" };
      }
    }

    return {
      item: items[items.length - 1],
      dropIndex: items.length,
      position: "after",
    };
  }

  clearLayerDropIndicator() {
    this.layerList
      .querySelectorAll(".drop-before, .drop-after")
      .forEach((item) => item.classList.remove("drop-before", "drop-after"));
  }

  handleLayerTouchStart(event) {
    if (this.isRendererBusy()) return;
    if (event.touches.length !== 1 || this.layerTouchDrag) {
      this.cancelLayerTouchDrag();
      return;
    }
    const control = event.target instanceof Element
      ? event.target.closest("input, button, select")
      : null;
    const touchReorderHandle = event.target instanceof Element
      ? event.target.closest("[data-layer-touch-reorder]")
      : null;
    if (control && !touchReorderHandle) {
      return;
    }

    const item = event.target instanceof Element
      ? event.target.closest('.layer-item[draggable="true"][data-layer-id]')
      : null;
    if (!item) {
      return;
    }

    const touch = event.touches[0];
    const layerId = item.dataset.layerId;
    const scrollElement = this.getLayerListScrollElement();
    this.layerTouchDrag = {
      active: false,
      identifier: touch.identifier,
      layerId,
      item,
      startX: touch.clientX,
      startY: touch.clientY,
      lastClientY: touch.clientY,
      scrollElement,
      touchReorder: Boolean(touchReorderHandle),
    };
    this.layerTouchDragTimer = window.setTimeout(() => {
      const layer = this.layers.find((candidate) => candidate.id === layerId);
      if (isCompositeLayer(layer) && !this.layerTouchDrag?.touchReorder) {
        this.layerTouchSuppressClickUntil = Date.now() + 500;
        this.showLayerContextMenu({
          layerId,
          clientX: touch.clientX,
          clientY: touch.clientY,
        });
        this.cancelLayerTouchDrag();
      } else {
        this.activateLayerTouchDrag();
      }
    }, LAYER_TOUCH_DRAG_DELAY_MS);
  }

  handleLayerTouchMove(event) {
    if (!this.layerTouchDrag) return;
    if (this.isRendererBusy()) {
      this.cancelLayerReorderGesture();
      return;
    }

    if (event.touches.length !== 1) {
      if (this.layerTouchDrag.active) {
        event.preventDefault();
        event.stopPropagation();
        this.layerTouchSuppressClickUntil = Date.now() + 500;
      }
      this.cancelLayerTouchDrag();
      return;
    }

    const touch = this.findLayerTouch(event.touches);
    if (!touch) {
      this.cancelLayerTouchDrag();
      return;
    }

    const drag = this.layerTouchDrag;
    const distance = Math.hypot(
      touch.clientX - drag.startX,
      touch.clientY - drag.startY,
    );

    if (!drag.active) {
      if (distance > LAYER_TOUCH_DRAG_CANCEL_PX) {
        this.cancelLayerTouchDrag();
      }
      return;
    }

    event.preventDefault();
    event.stopPropagation();
    drag.lastClientY = touch.clientY;
    this.updateLayerTouchDropPlacement(touch.clientY);
    this.updateLayerTouchAutoScroll(touch.clientY);
  }

  handleLayerTouchEnd(event) {
    if (!this.layerTouchDrag) return;
    if (this.isRendererBusy()) {
      this.cancelLayerReorderGesture();
      return;
    }

    const drag = this.layerTouchDrag;
    if (!this.findLayerTouch(event.changedTouches)) {
      return;
    }

    const wasActive = drag.active;
    if (wasActive) {
      event.preventDefault();
      event.stopPropagation();
      if (this.draggedLayerId && this.layerDropIndex !== null) {
        this.reorderGerberLayer(this.draggedLayerId, this.layerDropIndex);
      }
      this.layerTouchSuppressClickUntil = Date.now() + 500;
    }
    this.cancelLayerTouchDrag();
  }

  handleLayerTouchCancel(event) {
    if (!this.layerTouchDrag) return;
    if (this.layerTouchDrag.active) {
      event.preventDefault();
      event.stopPropagation();
      this.layerTouchSuppressClickUntil = Date.now() + 500;
    }
    this.cancelLayerTouchDrag();
  }

  activateLayerTouchDrag() {
    const drag = this.layerTouchDrag;
    if (!drag || drag.active) return;
    if (this.isRendererBusy()) {
      this.cancelLayerReorderGesture();
      return;
    }

    drag.active = true;
    this.draggedLayerId = drag.layerId;
    this.layerDropIndex = null;
    this.dropZone.classList.remove("drag-active");
    drag.item.classList.add("dragging", "touch-dragging");
    this.updateLayerTouchDropPlacement(drag.lastClientY);
  }

  cancelLayerTouchDrag() {
    if (this.layerTouchDragTimer !== null) {
      clearTimeout(this.layerTouchDragTimer);
      this.layerTouchDragTimer = null;
    }
    this.stopLayerTouchAutoScroll();
    if (this.layerTouchDrag?.item) {
      this.layerTouchDrag.item.classList.remove("dragging", "touch-dragging");
    }
    this.layerTouchDrag = null;
    this.draggedLayerId = null;
    this.layerDropIndex = null;
    this.layerTouchScrollVelocity = 0;
    this.clearLayerDropIndicator();
  }

  cancelLayerReorderGesture() {
    this.cancelLayerTouchDrag();
    this.layerList
      .querySelectorAll(".dragging, .touch-dragging")
      .forEach((item) => item.classList.remove("dragging", "touch-dragging"));
    this.dropZone.classList.remove("drag-active");
  }

  findLayerTouch(touchList) {
    const drag = this.layerTouchDrag;
    if (!drag) return null;
    return Array.from(touchList).find(
      (touch) => touch.identifier === drag.identifier,
    ) ?? null;
  }

  getLayerListScrollElement() {
    return this.layerList.closest(".layer-list-scroll") ?? this.layerList;
  }

  updateLayerTouchDropPlacement(clientY) {
    const placement = this.getLayerDropPlacement(clientY);
    if (!placement) return;

    this.layerDropIndex = placement.dropIndex;
    this.clearLayerDropIndicator();
    placement.item.classList.add(
      placement.position === "after" ? "drop-after" : "drop-before",
    );
  }

  updateLayerTouchAutoScroll(clientY) {
    const drag = this.layerTouchDrag;
    const scrollElement = drag?.scrollElement;
    if (!drag?.active || !scrollElement) return;

    const rect = scrollElement.getBoundingClientRect();
    let velocity = 0;
    if (clientY < rect.top + LAYER_TOUCH_AUTOSCROLL_EDGE_PX) {
      const ratio =
        (rect.top + LAYER_TOUCH_AUTOSCROLL_EDGE_PX - clientY) /
        LAYER_TOUCH_AUTOSCROLL_EDGE_PX;
      velocity = -Math.ceil(ratio * LAYER_TOUCH_AUTOSCROLL_MAX_PX);
    } else if (clientY > rect.bottom - LAYER_TOUCH_AUTOSCROLL_EDGE_PX) {
      const ratio =
        (clientY - (rect.bottom - LAYER_TOUCH_AUTOSCROLL_EDGE_PX)) /
        LAYER_TOUCH_AUTOSCROLL_EDGE_PX;
      velocity = Math.ceil(ratio * LAYER_TOUCH_AUTOSCROLL_MAX_PX);
    }

    this.layerTouchScrollVelocity = velocity;
    if (velocity === 0) {
      this.stopLayerTouchAutoScroll();
      return;
    }

    if (this.layerTouchScrollFrame === null) {
      this.layerTouchScrollFrame = requestAnimationFrame(() =>
        this.stepLayerTouchAutoScroll(),
      );
    }
  }

  stepLayerTouchAutoScroll() {
    this.layerTouchScrollFrame = null;
    const drag = this.layerTouchDrag;
    const scrollElement = drag?.scrollElement;
    if (!drag?.active || !scrollElement || this.layerTouchScrollVelocity === 0) {
      return;
    }

    scrollElement.scrollTop += this.layerTouchScrollVelocity;
    this.updateLayerTouchDropPlacement(drag.lastClientY);
    this.layerTouchScrollFrame = requestAnimationFrame(() =>
      this.stepLayerTouchAutoScroll(),
    );
  }

  stopLayerTouchAutoScroll() {
    if (this.layerTouchScrollFrame !== null) {
      cancelAnimationFrame(this.layerTouchScrollFrame);
      this.layerTouchScrollFrame = null;
    }
  }

  suppressLayerClickAfterTouchDrag(event) {
    if (Date.now() > this.layerTouchSuppressClickUntil) return;

    event.preventDefault();
    event.stopImmediatePropagation();
  }

  renderLayerList() {
    this.closeLayerContextMenu();
    const layerPanel = this.layerList.closest('[data-panel="layers"]');
    layerPanel?.classList.toggle(
      "composite-area-selection-active",
      Boolean(this.compositeSelection),
    );
    if (this.compositeSelection) {
      this.layerList.classList.remove("is-locked");
      this.renderCompositeAreaList();
      this.refreshIcons();
      return;
    }
    const locked = this.isRendererBusy();
    this.layerList.classList.toggle("is-locked", locked);
    renderLayerListView({
      container: this.layerList,
      layers: this.layers,
      locked,
      formatBounds: (layer) => this.formatLayerBounds(layer),
      onDragStart: (event, layerId) =>
        this.handleLayerDragStart(event, layerId),
      onDragEnd: (event) => this.handleLayerDragEnd(event),
      onColorChange: (layerId, color, alpha) =>
        this.updateLayerColor(layerId, color, alpha),
      onAlphaOverrideChange: (layerId, alpha) =>
        this.updateLayerAlphaOverride(layerId, alpha),
      onVisibilityChange: (layer, visible) => {
        if (locked) return;
        layer.visible = visible;
        if (!this.handleCompositeVisibilityDependencyChange(layer)) return;
        this.clearSelectedFeatureForHiddenLayer(layer);
        this.requestRender();
        this.updateUiState();
      },
      onToggleVisibility: (layer) => {
        if (locked) return;
        layer.visible = !layer.visible;
        if (!this.handleCompositeVisibilityDependencyChange(layer)) return;
        this.clearSelectedFeatureForHiddenLayer(layer);
        this.requestRender();
        this.updateUiState();
      },
      onContextMenu: (detail) => this.showLayerContextMenu(detail),
      onCreateComposite: () => void this.createCompositeLayer(),
      onOpenFiles: () => this.openFilePicker(),
      getGlobalAlpha: () => this.getCompositeAlpha(),
    });
    this.refreshIcons();
  }

  handleCompositeVisibilityDependencyChange(layer) {
    return this.handleCompositeVisibilityDependencyChanges([layer]);
  }

  handleCompositeVisibilityDependencyChanges(changedLayers) {
    for (const layer of changedLayers) {
      if (
        isCompositeLayer(layer) &&
        !layer.visible &&
        hasRendererLayerId(layer.layerId) &&
        !this.releaseHiddenCompositeRendererCache(layer)
      ) {
        return false;
      }
    }
    const changedGerberIds = new Set(
      changedLayers.filter(isGerberLayer).map((layer) => layer.id),
    );
    return changedGerberIds.size === 0 ||
      this.invalidateBoundsCompositeRendererDefinitions(changedGerberIds);
  }

  releaseHiddenCompositeRendererCache(layer) {
    try {
      this.wasmProcessor.release_composite_cache(layer.layerId);
      return true;
    } catch (error) {
      if (this.scheduleCompositeFatalRecovery(layer, error, `composite ${layer.name}`)) {
        return false;
      }
      this.addDiagnostic(
        "warning",
        "Composite cache release failed",
        `${getErrorMessage(error)}; rebuilding this composite when it is shown again.`,
      );
      return this.removeCompositeRendererLayer(layer);
    }
  }

  formatLayerBounds(layer) {
    if (isDrillLayer(layer)) {
      return this.formatDrillLayerMeta(layer);
    }

    if (!layer.bounds) {
      return layer.visible ? "visible" : "hidden";
    }

    const width = layer.bounds.maxX - layer.bounds.minX;
    const height = layer.bounds.maxY - layer.bounds.minY;
    return formatDimensionPair(width, height, this.measurementUnit);
  }

  formatDrillLayerMeta(layer) {
    const metadata = layer.drillMetadata ?? {};
    const tools = Array.isArray(metadata.tools) ? metadata.tools : [];
    const totalHits = Number(metadata.hitCount ?? 0);
    const totalSlots = Number(metadata.slotCount ?? 0);
    const parts = tools.slice(0, 3).map((tool) => {
      const count = Number(tool.hitCount ?? 0) + Number(tool.slotCount ?? 0);
      return `${this.formatDrillDiameter(tool.diameterMm)} x ${count}`;
    });
    if (tools.length > 3) {
      parts.push(`+${tools.length - 3}`);
    }

    const countText =
      totalSlots > 0
        ? `${totalHits} hits, ${totalSlots} slots`
        : `${totalHits} hits`;
    return [countText, ...parts].join("\n");
  }

  formatDrillDiameter(diameterMm) {
    const value = Number(diameterMm);
    if (!Number.isFinite(value)) {
      return "Ø ?";
    }

    if (this.measurementUnit === "inch") {
      return `Ø ${(value / 25.4).toFixed(4)} in`;
    }

    return `Ø ${value.toFixed(3)} mm`;
  }

  triggerCanvasResize() {
    // Dispatch resize event to notify canvas needs update
    window.dispatchEvent(new Event("resize"));
  }

  // File drop handlers
  handleDragOver(e) {
    if (this.draggedLayerId) return;

    e.preventDefault();
    e.stopPropagation();
    if (this.isRendererBusy()) {
      if (e.dataTransfer) {
        e.dataTransfer.dropEffect = "none";
      }
      this.dropZone.classList.remove("drag-active");
      return;
    }

    if (e.dataTransfer) {
      e.dataTransfer.dropEffect = "copy";
    }
    this.dropZone.classList.add("drag-active");
  }

  handleDragLeave(e) {
    if (this.draggedLayerId) return;

    e.preventDefault();
    e.stopPropagation();
    const isStillInside =
      e.relatedTarget instanceof Node
        ? this.dropZone.contains(e.relatedTarget)
        : this.isPointInsideElement(e.clientX, e.clientY, this.dropZone);

    if (!isStillInside) {
      this.dropZone.classList.remove("drag-active");
    }
  }

  async handleDrop(e) {
    if (this.draggedLayerId) return;

    e.preventDefault();
    e.stopPropagation();
    this.dropZone.classList.remove("drag-active");
    if (this.isRendererBusy()) return;

    // Folder drops (for example an unpacked ODB++ job) arrive as directory
    // entries; they must be resolved before the event finishes.
    const entries = getDroppedEntries(e.dataTransfer);
    if (entries.some((entry) => entry?.isDirectory)) {
      try {
        const items = await collectDroppedEntries(entries);
        if (items.length > 0) {
          this.startFileUpload(items);
        }
      } catch (error) {
        this.handleLayerLoadError("Dropped folder", error);
      }
      return;
    }

    const files = e.dataTransfer?.files;
    if (files?.length > 0) {
      this.startFileUpload(files);
    }
  }

  isPointInsideElement(clientX, clientY, element) {
    const rect = element.getBoundingClientRect();
    return (
      clientX >= rect.left &&
      clientX <= rect.right &&
      clientY >= rect.top &&
      clientY <= rect.bottom
    );
  }
}
