import { Check, ChevronDown, CornerDownLeft, Search } from "lucide-react";
import { useLayoutEffect, useRef, useState, type KeyboardEvent as ReactKeyboardEvent } from "react";
import "./model-input.css";

type ModelInputProps = {
  id: string;
  label: string;
  models?: string[];
  value: string;
  disabled?: boolean;
  openOnFetch?: number;
  onValueChange: (value: string) => void;
};

export function modelChoices(models: string[], query: string, value: string) {
  const text = query.trim();
  const key = text.toLowerCase();
  const matches = key ? models.filter((model) => model.toLowerCase().includes(key)) : models;
  const custom = !!text && !matches.length;
  const options = custom ? [text] : matches;
  const match = key ? options.findIndex((model) => model.toLowerCase() === key) : options.indexOf(value);
  return { options, custom, initial: Math.max(0, match) };
}

export function modelMenuPosition(
  field: Pick<DOMRect, "top" | "bottom" | "left" | "width">,
  viewport: Pick<VisualViewport, "height" | "width" | "offsetLeft" | "offsetTop">,
) {
  const edge = 8;
  const gap = 5;
  const maxHeight = 280;
  const below = viewport.offsetTop + viewport.height - field.bottom - gap - edge;
  const above = field.top - viewport.offsetTop - gap - edge;
  const flip = below < maxHeight && above > below;
  const width = Math.min(Math.max(224, field.width), Math.max(0, viewport.width - 2 * edge));
  const right = viewport.offsetLeft + viewport.width - edge;
  const left = Math.max(viewport.offsetLeft + edge, Math.min(field.left, right - width));
  return {
    width: `${width}px`,
    left: `${left}px`,
    top: `${flip ? field.top - gap : field.bottom + gap}px`,
    transform: flip ? "translateY(-100%)" : "none",
    maxHeight: `${Math.max(0, Math.min(maxHeight, flip ? above : below))}px`,
  };
}

export function ModelInput({ id, label, models = [], value, disabled, openOnFetch = 0, onValueChange }: ModelInputProps) {
  const field = useRef<HTMLInputElement>(null);
  const popup = useRef<HTMLDivElement>(null);
  const search = useRef<HTMLInputElement>(null);
  const list = useRef<HTMLDivElement>(null);
  const lastFetch = useRef(openOnFetch);
  const [menu, setMenu] = useState<{ query: string; index?: number } | null>(null);
  const open = !!menu && !disabled && models.length > 0;
  const { options, custom, initial } = modelChoices(models, menu?.query ?? "", value);
  const active = Math.min(menu?.index ?? initial, options.length - 1);
  const menuId = `${id}-picker`;
  const listId = `${id}-options`;

  function close() {
    setMenu(null);
    field.current?.focus({ preventScroll: true });
  }

  function choose(model: string) {
    if (model !== value) onValueChange(model);
    close();
  }

  // A timestamp already present on mount belongs to a previous editor session.
  useLayoutEffect(() => {
    if (!openOnFetch || openOnFetch === lastFetch.current) return;
    lastFetch.current = openOnFetch;
    if (!disabled && models.length) setMenu({ query: "" });
  }, [openOnFetch, disabled, models.length]);

  useLayoutEffect(() => {
    if (!open) {
      setMenu(null);
      return;
    }
    const input = field.current!;
    const panel = popup.current!;
    const viewport = window.visualViewport;
    function position(event?: Event) {
      if (event?.target instanceof Node && panel.contains(event.target)) return;
      const rect = input.getBoundingClientRect();
      const bounds = viewport ?? { width: window.innerWidth, height: window.innerHeight, offsetLeft: 0, offsetTop: 0 };
      Object.assign(panel.style, modelMenuPosition(rect, bounds));
    }

    // Radix listens on document in capture phase. Only intercept Esc inside this picker.
    function escape(event: KeyboardEvent) {
      if (event.key !== "Escape" || !event.composedPath().includes(panel)) return;
      event.stopPropagation();
      if (event.isComposing) return;
      event.preventDefault();
      close();
    }

    // The top layer escapes overflow and transforms without leaving the dialog's focus scope.
    panel.showPopover?.();
    position();
    search.current?.focus({ preventScroll: true });
    const resize = window.ResizeObserver && new ResizeObserver(() => position());
    resize?.observe(input);
    const visibility = window.IntersectionObserver && new IntersectionObserver(([entry]) => {
      if (!entry.isIntersecting) setMenu(null);
    });
    visibility?.observe(input);
    window.addEventListener("keydown", escape, true);
    window.addEventListener("scroll", position, true);
    window.addEventListener("resize", position);
    viewport?.addEventListener("resize", position);
    viewport?.addEventListener("scroll", position);
    return () => {
      resize?.disconnect();
      visibility?.disconnect();
      window.removeEventListener("keydown", escape, true);
      window.removeEventListener("scroll", position, true);
      window.removeEventListener("resize", position);
      viewport?.removeEventListener("resize", position);
      viewport?.removeEventListener("scroll", position);
    };
  }, [open]);

  useLayoutEffect(() => {
    list.current?.children[active]?.scrollIntoView?.({ block: "nearest" });
  }, [open, active, menu?.query]);

  function handleKey(event: ReactKeyboardEvent<HTMLInputElement>) {
    if (event.nativeEvent.isComposing || event.keyCode === 229 || disabled || !models.length) return;
    if (event.key === "ArrowDown" || event.key === "ArrowUp") {
      event.preventDefault();
      const down = event.key === "ArrowDown";
      if (menu) {
        setMenu({ ...menu, index: (active + (down ? 1 : -1) + options.length) % options.length });
      } else {
        setMenu({ query: "", index: !down && !models.includes(value) ? models.length - 1 : undefined });
      }
    } else if (menu && !menu.query && (event.key === "Home" || event.key === "End")) {
      event.preventDefault();
      setMenu({ ...menu, index: event.key === "Home" ? 0 : options.length - 1 });
    } else if (menu && event.key === "Enter") {
      event.preventDefault();
      choose(options[active]);
    }
  }

  return (
    <div className="model-input">
      <input
        ref={field}
        id={id}
        className="model-input__value"
        aria-label={label}
        aria-keyshortcuts={models.length ? "ArrowDown ArrowUp" : undefined}
        autoCapitalize="none"
        autoComplete="off"
        autoCorrect="off"
        spellCheck={false}
        value={value}
        disabled={disabled}
        placeholder={label === "审查模型" ? "跟随默认模型" : models.length ? "选择或输入模型 ID" : "输入模型 ID"}
        onChange={(event) => onValueChange(event.currentTarget.value)}
        onKeyDown={handleKey}
      />
      {models.length > 0 && (
        <button
          type="button"
          className="model-input__toggle"
          aria-label={`选择${label}`}
          aria-haspopup="dialog"
          aria-expanded={open}
          aria-controls={open ? menuId : undefined}
          disabled={disabled}
          onMouseDown={(event) => event.preventDefault()}
          onClick={() => open ? close() : setMenu({ query: "" })}
        >
          <ChevronDown size={16} aria-hidden="true" />
        </button>
      )}
      {open && (
        <div
          ref={popup}
          id={menuId}
          className="model-input__popup"
          popover="manual"
          role="dialog"
          aria-label={`选择${label}`}
          onMouseDown={(event) => {
            if (event.target !== search.current) event.preventDefault();
          }}
          onBlur={(event) => {
            if (!event.currentTarget.contains(event.relatedTarget)) setMenu(null);
          }}
        >
          <div className="model-input__search">
            <Search size={15} aria-hidden="true" />
            <input
              ref={search}
              role="combobox"
              aria-label={`搜索${label}`}
              aria-expanded="true"
              aria-controls={listId}
              aria-activedescendant={`${listId}-${active}`}
              aria-autocomplete="list"
              autoCapitalize="none"
              autoComplete="off"
              autoCorrect="off"
              spellCheck={false}
              placeholder="搜索模型 ID"
              value={menu.query}
              onChange={(event) => setMenu({ query: event.currentTarget.value })}
              onKeyDown={handleKey}
            />
          </div>
          <div ref={list} id={listId} className="model-input__list" role="listbox" aria-label={label} tabIndex={-1}>
            {options.map((model, index) => (
              <div
                key={model}
                id={`${listId}-${index}`}
                role="option"
                className="model-input__option"
                aria-selected={model === value}
                data-active={index === active}
                onClick={() => choose(model)}
              >
                <span>{custom ? `使用 ${model}` : model}</span>
                {model === value ? <Check size={16} strokeWidth={2.5} aria-hidden="true" />
                  : custom && <CornerDownLeft size={15} aria-hidden="true" />}
              </div>
            ))}
          </div>
        </div>
      )}
    </div>
  );
}
