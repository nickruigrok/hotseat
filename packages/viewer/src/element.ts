import { HotseatViewer } from "./viewer.ts";

/**
 * `<hotseat-viewer url="…" token="…">`: a Seat's live screen as a custom
 * element, for pages without a framework. Unstyled; style its canvas with
 * `hotseat-viewer::part(canvas)`.
 */
export class HotseatViewerElement extends HTMLElement {
  static readonly observedAttributes = ["url", "token"];

  /** The element's viewer: read its state, listen for `change`, take over. */
  readonly viewer = new HotseatViewer();
  readonly #canvas = document.createElement("canvas");

  constructor() {
    super();
    this.#canvas.setAttribute("part", "canvas");
    this.attachShadow({ mode: "open" }).append(this.#canvas);
  }

  connectedCallback(): void {
    this.#connect();
  }

  disconnectedCallback(): void {
    this.viewer.close();
  }

  attributeChangedCallback(): void {
    if (this.isConnected) {
      this.#connect();
    }
  }

  #connect(): void {
    const url = this.getAttribute("url") ?? "";
    const token = this.getAttribute("token") ?? "";
    if (url !== "" && token !== "") {
      this.viewer.connect({ canvas: this.#canvas, token, url });
    } else {
      this.viewer.close();
    }
  }
}

/** Registers `<hotseat-viewer>`, or the element under another name. */
export const defineHotseatViewer = (name = "hotseat-viewer"): void => {
  if (!customElements.get(name)) {
    customElements.define(name, HotseatViewerElement);
  }
};
