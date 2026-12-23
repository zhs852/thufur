import SwiftUI

/// The buttons under a list that add an item and remove the selected one.
struct AddRemoveButtons: View {
  var addHelp = L10n.add
  var canAdd = true
  var removeHelp = L10n.remove
  let canRemove: Bool
  let add: () -> Void
  let remove: () -> Void

  var body: some View {
    ControlGroup {
      Button(action: add) { Image(systemName: "plus") }
        .help(addHelp.text).disabled(!canAdd)
      Button(action: remove) { Image(systemName: "minus") }
        .help(removeHelp.text).disabled(!canRemove)
    }.controlSize(.small)
  }
}
