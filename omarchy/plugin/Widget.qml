import QtQuick
import qs.Commons as Commons
import qs.Ui

BarWidget {
  id: root
  moduleName: "ferdousbhai.recall"
  implicitWidth: button.implicitWidth
  implicitHeight: button.implicitHeight

  // The bar hands itself over as a plain QtObject; a var lets its run() be called without qmllint guessing.
  readonly property var host: root.bar

  Commons.Translations { id: strings; directory: Qt.resolvedUrl("i18n") }

  WidgetButton {
    id: button
    anchors.fill: parent
    bar: root.bar
    text: "󰍉"
    tooltipText: strings.t("widget.tooltip")
    horizontalMargin: 8
    onPressed: function(mouseButton) {
      // The panel belongs to the shell's panel loader, not to this widget, so one panel serves every monitor's
      // bar and the hotkey works with the widget removed. recall-shell is the launcher `recall setup` writes for
      // the shell it found running; where Recall is not set up (the plugin was added by itself), the shell's own
      // command opens the panel, which says what is missing.
      if (root.host) root.host.run("if command -v recall-shell >/dev/null 2>&1; then exec recall-shell shell toggle ferdousbhai.recall '{}'; else exec omarchy-shell shell toggle ferdousbhai.recall '{}'; fi")
    }
  }
}
