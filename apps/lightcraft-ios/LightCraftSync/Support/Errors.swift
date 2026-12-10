// The engine's errors, as the sentence the engine wrote (UniFFI's default errorDescription is the
// case dump, which is no use on screen).

import Foundation

func engineErrorText(_ error: Error) -> String {
    if let error = error as? MobileError {
        switch error {
        case .Command(let message), .Render(let message), .Library(let message), .NoPhoto(let message):
            return message
        }
    }
    return error.localizedDescription
}
