//! The windows-link 0.2.1 macro with two Win7 COM import overrides.
#![no_std]

/// Defines an external function to import.
#[cfg(all(windows, target_arch = "x86"))]
#[macro_export]
macro_rules! link {
    ($library:literal $abi:literal $($link_name:literal)? fn $($function:tt)*) => (
        #[link(name = $library, kind = "raw-dylib", modifiers = "+verbatim", import_name_type = "undecorated")]
        extern $abi {
            $(#[link_name=$link_name])?
            pub fn $($function)*;
        }
    )
}

/// Defines an external function to import.
#[cfg(all(windows, not(target_arch = "x86")))]
#[macro_export]
macro_rules! link {
    // These COM APIs are exported by ole32 before combase was introduced.
    ("combase.dll" $abi:literal fn CoCreateFreeThreadedMarshaler $($signature:tt)*) => (
        $crate::link!(@com $abi fn CoCreateFreeThreadedMarshaler $($signature)*);
    );
    ("combase.dll" $abi:literal fn CoTaskMemFree $($signature:tt)*) => (
        $crate::link!(@com $abi fn CoTaskMemFree $($signature)*);
    );
    (@com $abi:literal fn $($function:tt)*) => (
        #[cfg(target_vendor = "win7")]
        $crate::link!(@raw "ole32.dll" $abi fn $($function)*);
        #[cfg(not(target_vendor = "win7"))]
        $crate::link!(@raw "combase.dll" $abi fn $($function)*);
    );
    ($library:literal $abi:literal $($link_name:literal)? fn $($function:tt)*) => (
        $crate::link!(@raw $library $abi $($link_name)? fn $($function)*);
    );
    (@raw $library:literal $abi:literal $($link_name:literal)? fn $($function:tt)*) => (
        #[link(name = $library, kind = "raw-dylib", modifiers = "+verbatim")]
        extern $abi {
            $(#[link_name=$link_name])?
            pub fn $($function)*;
        }
    );
}

/// Defines an external function to import.
#[cfg(not(windows))]
#[macro_export]
macro_rules! link {
    ($library:literal $abi:literal $($link_name:literal)? fn $($function:tt)*) => (
        extern $abi {
            pub fn $($function)*;
        }
    )
}
