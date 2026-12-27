//! What the window library has no words for, told to WinUI itself: styles in
//! the resources of the application, which apply to every new element.

use std::ffi::c_void;
use std::ptr;

use windows::Foundation::Collections::IVector;
use windows_core::{factory, IInspectable, IInspectable_Vtbl, IUnknown, Interface};
use windows_core::{Result, RuntimeName, GUID, HRESULT, HSTRING};

/// Right to left, for everything: elements inherit it from the borders around
/// them, but dialogs are not in the window's tree.
const RIGHT_TO_LEFT: &str = "\
    <Style TargetType='Border'><Setter Property='FlowDirection' Value='RightToLeft'/></Style>\
    <Style TargetType='ContentDialog' BasedOn='{StaticResource DefaultContentDialogStyle}'>\
      <Setter Property='FlowDirection' Value='RightToLeft'/>\
    </Style>";

/// Sliders do not show their value beside the thumb: it is a number of
/// seconds. The view shows the time.
const SLIDER: &str = "\
    <Style TargetType='Slider' BasedOn='{StaticResource DefaultSliderStyle}'>\
      <Setter Property='IsThumbToolTipEnabled' Value='False'/>\
    </Style>";

/// Text boxes for a PIN: large digits, in the middle, and digits on a touch
/// keyboard. Without wrapping there would be a button to clear it.
const PIN: &str = "\
    <Style TargetType='TextBox' BasedOn='{StaticResource DefaultTextBoxStyle}'>\
      <Setter Property='FontSize' Value='28'/>\
      <Setter Property='CharacterSpacing' Value='100'/>\
      <Setter Property='TextWrapping' Value='Wrap'/>\
      <Setter Property='InputScope' Value='Number'/>\
    </Style>";

/// The application's styles; for the thread of the window.
pub struct Styles {
    dictionaries: IVector<IInspectable>,
    for_pin: bool,
}

impl Styles {
    /// Once the application runs, before it shows anything.
    pub fn new(right_to_left: bool) -> Result<Styles> {
        /// The colours of the system's contrast themes are right as they are.
        /// By default, every text gets a box behind it, on buttons as well.
        const NO_ADJUSTMENT: u32 = 0;
        // SAFETY: calls as WinUI declares them. A vector of dictionaries is
        // one of objects, too.
        let dictionaries = unsafe {
            let class = factory::<Application, IApplicationStatics>()?;
            let application: IApplication = get(&class, class.vtable().current)?;
            let set = application.vtable().set_high_contrast_adjustment;
            set(application.as_raw(), NO_ADJUSTMENT).ok()?;
            let resources: IResourceDictionary = get(&application, application.vtable().resources)?;
            get(&resources, resources.vtable().merged_dictionaries)?
        };
        let styles = Styles {
            dictionaries,
            for_pin: false,
        };
        styles.append(SLIDER)?;
        if right_to_left {
            styles.append(RIGHT_TO_LEFT)?;
        }
        Ok(styles)
    }

    /// Whether the next text boxes are for a PIN.
    pub fn for_pin(&mut self, on: bool) {
        if on == self.for_pin {
            return;
        }
        let done = if on {
            self.append(PIN)
        } else {
            self.dictionaries.RemoveAtEnd()
        };
        match done {
            Ok(()) => self.for_pin = on,
            Err(e) => eprintln!("crabplay: cannot style the PIN: {e}"),
        }
    }

    fn append(&self, styles: &str) -> Result<()> {
        let xaml = format!(
            "<ResourceDictionary \
             xmlns='http://schemas.microsoft.com/winfx/2006/xaml/presentation' \
             xmlns:x='http://schemas.microsoft.com/winfx/2006/xaml'>{styles}</ResourceDictionary>"
        );
        // SAFETY: a call as WinUI declares it, with a string that outlives it.
        let dictionary = unsafe {
            let class = factory::<XamlReader, IXamlReaderStatics>()?;
            let xaml = HSTRING::from(&xaml);
            let mut object = ptr::null_mut();
            let load = class.vtable().load;
            load(class.as_raw(), std::mem::transmute_copy(&xaml), &mut object).ok()?;
            IUnknown::from_raw(object).cast::<IResourceDictionary>()?
        };
        // SAFETY: every WinRT interface starts like `IInspectable`.
        self.dictionaries
            .Append(unsafe { &IInspectable::from_raw(dictionary.into_raw()) })
    }
}

/// A method that returns an object through a pointer.
type Get = unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT;

/// # Safety
/// `method` is one of `object`, and returns a `T`.
unsafe fn get<T: Interface>(object: &impl Interface, method: Get) -> Result<T> {
    let mut value = ptr::null_mut();
    // SAFETY: see above; what is returned belongs to the caller.
    unsafe {
        method(object.as_raw(), &mut value).ok()?;
        Ok(T::from_raw(value))
    }
}

macro_rules! class {
    ($name:ident = $path:literal) => {
        struct $name;

        impl RuntimeName for $name {
            const NAME: &'static str = $path;
        }
    };
}

class!(Application = "Microsoft.UI.Xaml.Application");
class!(XamlReader = "Microsoft.UI.Xaml.Markup.XamlReader");

/// An interface, with its methods up to the last one that is used here.
macro_rules! interface {
    ($name:ident = $id:literal, $table:ident { $($method:ident: $type:ty),* $(,)? }) => {
        #[repr(transparent)]
        #[derive(Clone)]
        struct $name(IUnknown);

        #[repr(C)]
        struct $table {
            base: IInspectable_Vtbl,
            $($method: $type,)*
        }

        // SAFETY: a COM pointer; the ID and the table are those of Microsoft.UI.Xaml.winmd.
        unsafe impl Interface for $name {
            type Vtable = $table;
            const IID: GUID = GUID::from_u128($id);
        }
    };
}

interface!(
    IApplicationStatics = 0x4e0d09f5_4358_512c_a987_503b52848e95,
    ApplicationStatics { current: Get }
);
interface!(IApplication = 0x06a8f4e7_1146_55af_820d_ebd55643b021, ApplicationTable {
    resources: Get,
    _others: [usize; 7],
    set_high_contrast_adjustment: unsafe extern "system" fn(*mut c_void, u32) -> HRESULT,
});
interface!(
    IResourceDictionary = 0x1b690975_a710_5783_a6e1_15836f6186c2,
    DictionaryTable {
        _others: [usize; 2],
        merged_dictionaries: Get,
    }
);
interface!(IXamlReaderStatics = 0x82a4cd9e_435e_5aeb_8c4f_300cece45cae, XamlReaderStatics {
    load: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut *mut c_void) -> HRESULT,
});
