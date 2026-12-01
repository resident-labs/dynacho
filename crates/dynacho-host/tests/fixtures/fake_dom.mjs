class FakeText {
  /** @param {string} text */
  constructor(text) {
    this.nodeType = 3;
    this.data = text;
    this.parentNode = null;
  }

  get textContent() {
    return this.data;
  }
}

class FakeElement {
  /**
   * @param {FakeDocument} doc
   * @param {string} tag
   * @param {string | null} ns
   */
  constructor(doc, tag, ns) {
    this.nodeType = 1;
    this.ownerDocument = doc;
    this.tagName = tag.toUpperCase();
    this.namespaceURI = ns;
    /** @type {Array<FakeElement | FakeText>} */
    this.childNodes = [];
    this.parentNode = null;
    /** @type {Map<string, string>} */
    this.attributes = new Map();
    /** @type {Record<string, string>} */
    this.dataset = {};
    /** @type {Map<string, Array<(event: unknown) => void>>} */
    this.listeners = new Map();
    this.className = "";
    this.id = "";
    this.hidden = false;
    this.disabled = false;
    this.type = "";
    this.title = "";
    this.value = "";
    const owner = this;
    this.classList = {
      /** @param {string} name */
      contains: (name) => owner.className.split(/\s+/).includes(name),
      /**
       * @param {string} name
       * @param {boolean} [force]
       */
      toggle(name, force) {
        const names = owner.className.split(/\s+/).filter(Boolean);
        const has = names.includes(name);
        const want = force ?? !has;
        owner.className = (want ? (has ? names : [...names, name]) : names.filter((n) => n !== name)).join(" ");
        return want;
      },
    };
  }

  get children() {
    return this.childNodes.filter((node) => node instanceof FakeElement);
  }

  get textContent() {
    return this.childNodes.map((node) => node.textContent).join("");
  }

  set textContent(value) {
    this.replaceChildren(new FakeText(String(value)));
  }

  /** @param {...(FakeElement | FakeText | string)} nodes */
  append(...nodes) {
    for (const raw of nodes) {
      const node = typeof raw === "string" ? new FakeText(raw) : raw;
      if (node.parentNode) node.parentNode.childNodes = node.parentNode.childNodes.filter((n) => n !== node);
      node.parentNode = this;
      this.childNodes.push(node);
    }
  }

  /** @param {...(FakeElement | FakeText | string)} nodes */
  replaceChildren(...nodes) {
    for (const node of this.childNodes) node.parentNode = null;
    this.childNodes = [];
    this.append(...nodes);
  }

  remove() {
    if (!this.parentNode) return;
    this.parentNode.childNodes = this.parentNode.childNodes.filter((n) => n !== this);
    this.parentNode = null;
  }

  /**
   * @param {string} name
   * @param {string} value
   */
  setAttribute(name, value) {
    this.attributes.set(name, String(value));
  }

  /** @param {string} name */
  getAttribute(name) {
    return this.attributes.get(name) ?? null;
  }

  /**
   * @param {string} type
   * @param {(event: unknown) => void} listener
   */
  addEventListener(type, listener) {
    this.listeners.set(type, [...(this.listeners.get(type) ?? []), listener]);
  }

  /**
   * @param {string} type
   * @param {Record<string, unknown>} [init]
   */
  dispatch(type, init = {}) {
    const event = { type, target: this, defaultPrevented: false, preventDefault() { this.defaultPrevented = true; }, ...init };
    for (const listener of this.listeners.get(type) ?? []) listener(event);
    return event;
  }

  click() {
    if (!this.disabled) this.dispatch("click");
  }

  focus() {
    this.ownerDocument.activeElement = this;
  }

  select() {}

  /** @param {FakeElement | null} other */
  contains(other) {
    for (let node = other; node; node = node.parentNode) if (node === this) return true;
    return false;
  }

  /** @returns {FakeElement[]} */
  descendants() {
    return this.children.flatMap((child) => [child, ...child.descendants()]);
  }

  /** @param {string} name */
  find(name) {
    return this.descendants().find((node) => node.classList.contains(name)) ?? null;
  }

  /** @param {string} name */
  findAll(name) {
    return this.descendants().filter((node) => node.classList.contains(name));
  }
}

export class FakeDocument {
  /** @param {{ clipboard?: { writeText: (text: string) => Promise<void> } }} [options] */
  constructor(options = {}) {
    this.head = new FakeElement(this, "head", null);
    this.body = new FakeElement(this, "body", null);
    /** @type {FakeElement | null} */
    this.activeElement = this.body;
    /** @type {Map<string, Array<(event: unknown) => void>>} */
    this.listeners = new Map();
    this.defaultView = { navigator: { clipboard: options.clipboard } };
    /** @type {string[]} */
    this.execCommands = [];
  }

  /** @param {string} tag */
  createElement(tag) {
    return new FakeElement(this, tag, null);
  }

  /**
   * @param {string} ns
   * @param {string} tag
   */
  createElementNS(ns, tag) {
    return new FakeElement(this, tag, ns);
  }

  /** @param {string} id */
  getElementById(id) {
    return [this.head, this.body].flatMap((root) => root.descendants()).find((node) => node.id === id) ?? null;
  }

  /**
   * @param {string} type
   * @param {(event: unknown) => void} listener
   */
  addEventListener(type, listener) {
    this.listeners.set(type, [...(this.listeners.get(type) ?? []), listener]);
  }

  /**
   * @param {string} type
   * @param {(event: unknown) => void} listener
   */
  removeEventListener(type, listener) {
    this.listeners.set(type, (this.listeners.get(type) ?? []).filter((l) => l !== listener));
  }

  /**
   * @param {string} key
   * @param {Record<string, unknown>} [init]
   */
  key(key, init = {}) {
    const event = { type: "keydown", key, defaultPrevented: false, preventDefault() { this.defaultPrevented = true; }, ...init };
    for (const listener of this.listeners.get("keydown") ?? []) listener(event);
    return event;
  }

  /** @param {string} command */
  execCommand(command) {
    this.execCommands.push(command);
    return true;
  }
}
