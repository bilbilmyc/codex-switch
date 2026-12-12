import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it } from "vitest";
import { ModelInput, modelChoices, modelMenuPosition } from "./ModelInput";

const models = ["relay/alpha-mini", "relay/Alpha", "beta"];
const props = { id: "editor-model", label: "默认模型", value: models[1], onValueChange: () => {} };

describe("ModelInput", () => {
  it("keeps the editable input ID and provides a non-submitting picker button", () => {
    const html = renderToStaticMarkup(<ModelInput {...props} models={models} />);
    expect(html).toMatch(/<input[^>]*id="editor-model"[^>]*aria-label="默认模型"[^>]*value="relay\/Alpha"/);
    expect(html).toMatch(/<button[^>]*type="button"[^>]*aria-label="选择默认模型"[^>]*aria-expanded="false"/);
    expect(html).not.toContain("<select");
  });

  it("accepts manual IDs without a catalog and keeps the review model hint", () => {
    const html = renderToStaticMarkup(<ModelInput {...props} value="local/test" />);
    expect(html).toContain('value="local/test"');
    expect(html).not.toContain("<button");
    const review = renderToStaticMarkup(<ModelInput {...props} label="审查模型" models={[]} value="" />);
    expect(review).toContain('placeholder="跟随默认模型"');
  });

  it("disables both editing and browsing", () => {
    const html = renderToStaticMarkup(<ModelInput {...props} models={models} disabled />);
    expect(html).toMatch(/<input[^>]* disabled/);
    expect(html).toMatch(/<button[^>]* disabled/);
  });

  it("starts with the whole catalog even when the field already contains a model", () => {
    expect(modelChoices(models, "", models[1])).toEqual({ options: models, initial: 1, custom: false });
    expect(modelChoices(models, "", "unlisted").options).toEqual(models);
  });

  it("matches substrings case-insensitively and keeps the original IDs", () => {
    expect(modelChoices(models, "  ALphA ", "beta").options).toEqual(models.slice(0, 2));
    expect(modelChoices(models, "RELAY/ALPHA", "beta").initial).toBe(1);
  });

  it("offers an unlisted ID as an explicit choice and restores all options when cleared", () => {
    expect(modelChoices(models, " Custom/v1 ", "beta")).toEqual({ options: ["Custom/v1"], initial: 0, custom: true });
    expect(modelChoices(models, " ", "beta").options).toEqual(models);
  });
});

describe("model picker placement", () => {
  const screen = { offsetLeft: 0, offsetTop: 0, width: 800, height: 600 };
  const input = { left: 64, top: 50, bottom: 90, width: 320 };

  it("aligns to the field and flips above it near the bottom", () => {
    expect(modelMenuPosition(input, screen)).toMatchObject({ left: "64px", top: "95px", width: "320px", transform: "none" });
    const above = modelMenuPosition({ ...input, top: 535, bottom: 575 }, screen);
    expect(above).toMatchObject({ top: "530px", transform: "translateY(-100%)" });
  });

  it("limits height and width within a narrow, shifted visual viewport", () => {
    const viewport = { offsetLeft: 40, offsetTop: 60, width: 210, height: 240 };
    const style = modelMenuPosition({ ...input, left: 164, top: 120, bottom: 160 }, viewport);
    expect(style).toMatchObject({ left: "48px", width: "194px", maxHeight: "127px", top: "165px" });
  });
});
