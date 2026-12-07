//
// Copyright 2024 Signal Messenger, LLC
// SPDX-License-Identifier: AGPL-3.0-only
//

import Foundation

extension FeatureBuild {
#if DEBUG
    static let current: FeatureBuild = .dev
#else
<<<<<<< HEAD
    static let current: FeatureBuild = .production
=======
    static let current: FeatureBuild = .beta
>>>>>>> upstream/8.40.0.2047
#endif
}
