import XCTest

@testable import Thufur

final class DiskSizeTests: XCTestCase {
  func testSizesRoundToTwoDecimalsAndWholeMiB() {
    XCTAssertEqual(DiskSize.mib(gigabytes: Decimal(string: "0.1")!), 102)
    XCTAssertEqual(DiskSize.mib(gigabytes: Decimal(string: "1.25")!), 1280)
    XCTAssertEqual(DiskSize.mib(gigabytes: Decimal(string: "0.333")!), 338)
    XCTAssertEqual(DiskSize.mib(gigabytes: 20), 20 << 10)
    XCTAssertEqual(DiskSize.gigabytes(mib: 20 << 10), 20)
    XCTAssertEqual(DiskSize.gigabytes(mib: 102), Decimal(string: "0.1")!)
    for hundredths in 10...300 {
      let size = Decimal(hundredths) / 100
      XCTAssertEqual(DiskSize.gigabytes(mib: DiskSize.mib(gigabytes: size)), size)
    }
    // An existing disk never reads smaller than it is.
    XCTAssertEqual(DiskSize.gigabytes(mib: 1005, atLeast: true), Decimal(string: "0.99")!)
  }
}
