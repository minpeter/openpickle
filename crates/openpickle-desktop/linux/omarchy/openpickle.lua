-- Omarchy Hyprland window rule for OpenPickle (GPUI native desktop app).
-- Copy or require from ~/.config/hypr/hyprland.conf / Omarchy user apps config.
-- OpenPickle sets Wayland app_id = "openpickle" and matches Omarchy's active colors.toml.

if type(o) == "table" and type(o.window) == "function" then
  o.window({ class = "^openpickle$" }, {
    float = true,
    size = "440 860",
    center = true,
  })
end
