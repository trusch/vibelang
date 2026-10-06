;;; vibelang-templates.el --- Snippet templates for VibeLang mode -*- lexical-binding: t -*-

;;; Commentary:
;; Provides snippet/template support for vibelang-mode via tempel (preferred)
;; or yasnippet (fallback).  Call `vibelang-setup-templates' from the mode hook.

;;; Code:

(defvar vibelang-tempel-templates
  '(vibelang-mode
    ("voi" "let " (p "kick" name) " = voice(\"" (p "kick") "\")\n"
     "    .synth(\"" (p "kick_808") "\")\n"
     "    .gain(" (p "1.0" gain) ");\n")
    ("grp" "let " (p "drums" name) " = group(\"" (p "Drums") "\").body(|| {\n"
     "    " p "\n"
     "});\n")
    ("pat" "let " (p "beat" name) " = pattern(\"" (p "beat") "\")\n"
     "    .on(" (p "kick") ").step(\"" (p "x... x... x... x...") "\").start();\n")
    ("mel" "let " (p "line" name) " = melody(\"" (p "line") "\")\n"
     "    .on(" (p "kick") ").notes(\"" (p "C4 - E4 -") "\").start();\n")
    ("fx" "let " (p "room" name) " = fx(\"" (p "room") "\")\n"
     "    .synth(\"" (p "reverb") "\").param(\"mix\", " (p "0.3") ").apply();\n")
    ("loop" "midi_device(\"" (p "Keyboard") "\")\n"
     "    .looper()\n"
     "    .to(" (p "kick") ");\n")
    ("cc" "midi_device(\"" (p "Keyboard") "\")\n"
     "    .map_cc(" (p "14" cc) ")\n"
     "    .to(" (p "group(\"Drums\")") ", \"" (p "amp") "\", 0.0, 1.0);\n"))
  "VibeLang tempel templates.")

(defun vibelang-setup-templates ()
  "Load VibeLang templates for the current buffer."
  (cond
   ((require 'tempel nil t)
    (add-to-list 'tempel-template-sources 'vibelang-tempel-templates))
   ((require 'yasnippet nil t)
    (let ((snip-dir (expand-file-name "vibelang-snippets"
                                      (file-name-directory (or load-file-name buffer-file-name)))))
      (when (file-directory-p snip-dir)
        (add-to-list 'yas-snippet-dirs snip-dir)
        (yas-load-directory snip-dir))))))

(provide 'vibelang-templates)
;;; vibelang-templates.el ends here
