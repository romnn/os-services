# Only the static release library, which the driver of the microphone links.
set(VCPKG_BUILD_TYPE release)

vcpkg_from_github(
    OUT_SOURCE_PATH SOURCE_PATH
    REPO gavv/libASPL
    REF "v${VERSION}"
    SHA512 6709aebfebc9d479d5a140013ddb0c2f3a1a0013564219a2c5bfb037bf30c8b25ddddc4f950cedb1631971e13f60ea19c606bb72917a02c7c07af3a29d1cf2f5
    HEAD_REF main
)

# It asks Git for its version, and the archive has no repository.
vcpkg_replace_string("${SOURCE_PATH}/CMakeLists.txt" "git describe --tags --abbrev=0" "echo v${VERSION}")
# Ninja takes the empty names of these for one file that several rules make.
vcpkg_replace_string("${SOURCE_PATH}/CMakeLists.txt" [["${BYPRODUCTS}"]] [[${BYPRODUCTS}]])

vcpkg_cmake_configure(
    SOURCE_PATH "${SOURCE_PATH}"
    # The oldest macOS that the service runs on.
    OPTIONS -DCMAKE_OSX_DEPLOYMENT_TARGET=12.3
)
vcpkg_cmake_install()
# build.rs names the library itself.
file(REMOVE_RECURSE "${CURRENT_PACKAGES_DIR}/lib/cmake")
vcpkg_install_copyright(FILE_LIST
    "${SOURCE_PATH}/LICENSE"
    "${SOURCE_PATH}/LICENSE.apple2012"
    "${SOURCE_PATH}/LICENSE.apple2020"
)
