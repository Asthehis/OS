#![feature(abi_x86_interrupt)]
#![no_std]
#![no_main]

extern crate alloc;

use alloc::boxed::Box;
use alloc::string::{String, ToString};
use alloc::vec;
use linked_list_allocator::LockedHeap;
use core::fmt::{self, Write};
use core::panic::PanicInfo;
use spinning_top::Spinlock;
use x86_64::structures::idt::{InterruptDescriptorTable, InterruptStackFrame};
use lazy_static::lazy_static;
use x86_64::structures::tss::TaskStateSegment;
use x86_64::structures::gdt::{GlobalDescriptorTable, Descriptor, SegmentSelector};
use x86_64::registers::segmentation::{CS, Segment};
use x86_64::instructions::tables::load_tss;
use x86_64::VirtAddr;
use pic8259::ChainedPics;
use pc_keyboard::{layouts, DecodedKey, HandleControl, Keyboard, ScancodeSet1};

pub const PIC_1_OFFSET: u8 = 32;
pub const PIC_2_OFFSET: u8 = PIC_1_OFFSET + 8;

pub static PICS: Spinlock<ChainedPics> =
    Spinlock::new(unsafe { ChainedPics::new(PIC_1_OFFSET, PIC_2_OFFSET) });

lazy_static! {
static ref KEYBOARD: Spinlock<Keyboard<layouts::Azerty, ScancodeSet1>> =
    Spinlock::new(Keyboard::new(
        ScancodeSet1::new(),
        layouts::Azerty,
        HandleControl::Ignore
    ));
}

// ── Couleurs ──────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy)]
#[repr(u8)]
pub enum Color {
    Black = 0, Blue = 1, Green = 2, Cyan = 3,
    Red = 4, Magenta = 5, Brown = 6, LightGray = 7,
    DarkGray = 8, LightBlue = 9, LightGreen = 10, LightCyan = 11,
    LightRed = 12, Pink = 13, Yellow = 14, White = 15,
}

#[derive(Debug, Clone, Copy)]
#[repr(transparent)]
pub struct ColorCode(u8);

impl ColorCode {
    pub fn new(fg: Color, bg: Color) -> Self {
        ColorCode((bg as u8) << 4 | fg as u8)
    }
}

// ── Caractère VGA (2 octets : ascii + couleur) ────────────────────────────────

#[derive(Debug, Clone, Copy)]
#[repr(C)]
struct VgaChar {
    ascii: u8,
    color: ColorCode,
}

// ── Buffer VGA (80 colonnes × 25 lignes) ──────────────────────────────────────

const BUFFER_WIDTH:  usize = 80;
const BUFFER_HEIGHT: usize = 25;

#[repr(transparent)]
struct VgaBuffer {
    chars: [[VgaChar; BUFFER_WIDTH]; BUFFER_HEIGHT],
}

// ── Writer ────────────────────────────────────────────────────────────────────

pub struct Writer {
    col:    usize,
    color:  ColorCode,
    buffer: &'static mut VgaBuffer,
}

impl Writer {
    pub fn write_byte(&mut self, byte: u8) {
        match byte {
            b'\n' => self.new_line(),
            byte  => {
                if self.col >= BUFFER_WIDTH {
                    self.new_line();
                }
                let row = BUFFER_HEIGHT - 1;
                self.buffer.chars[row][self.col] = VgaChar {
                    ascii: byte,
                    color: self.color,
                };
                self.col += 1;
            }
        }
    }

    fn new_line(&mut self) {
        for row in 1..BUFFER_HEIGHT {
            for col in 0..BUFFER_WIDTH {
                self.buffer.chars[row - 1][col] = self.buffer.chars[row][col];
            }
        }
        self.clear_row(BUFFER_HEIGHT - 1);
        self.col = 0;
    }

    fn clear_row(&mut self, row: usize) {
        let blank = VgaChar { ascii: b' ', color: self.color };
        for col in 0..BUFFER_WIDTH {
            self.buffer.chars[row][col] = blank;
        }
    }

    // Change la couleur du texte à la volée
    pub fn set_color(&mut self, fg: Color, bg: Color) {
        self.color = ColorCode::new(fg, bg);
    }

    // À ajouter dans impl Writer
    pub fn backspace(&mut self) {
        if self.col > 0 {
            self.col -= 1; // On recule d'une case
            let row = BUFFER_HEIGHT - 1;
            let blank = VgaChar { ascii: b' ', color: self.color };
            self.buffer.chars[row][self.col] = blank; // On écrase avec un espace
        }
    }
}

impl fmt::Write for Writer {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for byte in s.bytes() {
            self.write_byte(byte);
        }
        Ok(())
    }
}

// ── Writer global ─────────────────────────────────────────────────────────────
//
// CORRECTION : on stocke Option<Writer> initialisé à None.
// L'adresse 0xb8000 est une adresse hardware — Rust interdit de l'utiliser
// comme référence statique à la compilation. On l'initialise au runtime
// dans init_writer(), appelée en tout premier dans _start().

pub static WRITER: Spinlock<Option<Writer>> = Spinlock::new(None);

pub fn init_writer() {
    let mut w = WRITER.lock();
    *w = Some(Writer {
        col:    0,
        color:  ColorCode(0x0E), // jaune sur noir
        buffer: unsafe { &mut *(0xb8000 as *mut VgaBuffer) },
    });
}

// ── Macros ────────────────────────────────────────────────────────────────────

#[macro_export]
macro_rules! kprint {
    ($($arg:tt)*) => {
        if let Some(ref mut w) = *$crate::WRITER.lock() {
            w.write_fmt(format_args!($($arg)*)).unwrap();
        }
    };
}

#[macro_export]
macro_rules! kprintln {
    ()            => ($crate::kprint!("\n"));
    ($($arg:tt)*) => ($crate::kprint!("{}\n", format_args!($($arg)*)));
}

#[macro_export]
macro_rules! kbackspace {
    () => {
        if let Some(ref mut w) = *$crate::WRITER.lock() {
            w.backspace();
        }
    };
}

// ── Macro pour changer la couleur ─────────────────────────────────────────────

#[macro_export]
macro_rules! kset_color {
    ($fg:expr, $bg:expr) => {
        if let Some(ref mut w) = *$crate::WRITER.lock() {
            w.set_color($fg, $bg);
        }
    };
}

// ── TSS et GDT ────────────────────────────────────────────────────────────────

pub const DOUBLE_FAULT_IST_INDEX: u16 = 0;

lazy_static! {
    static ref TSS: TaskStateSegment = {
        let mut tss = TaskStateSegment::new();
        // On crée une pile de secours de 20 Ko
        tss.interrupt_stack_table[DOUBLE_FAULT_IST_INDEX as usize] = {
            const STACK_SIZE: usize = 4096 * 5;
            static mut STACK: [u8; STACK_SIZE] = [0; STACK_SIZE];

            let stack_start = VirtAddr::from_ptr({ &raw const STACK });
            let stack_end = stack_start + STACK_SIZE;
            stack_end // Sur x86, la pile grandit vers le bas, on donne donc la fin
        };
        tss
    };
}

lazy_static! {
    static ref GDT: (GlobalDescriptorTable, Selectors) = {
        let mut gdt = GlobalDescriptorTable::new();
        let code_selector = gdt.add_entry(Descriptor::kernel_code_segment());
        let tss_selector = gdt.add_entry(Descriptor::tss_segment(&TSS));
        (gdt, Selectors { code_selector, tss_selector })
    };
}

struct Selectors {
    code_selector: SegmentSelector,
    tss_selector: SegmentSelector,
}

pub fn init_gdt() {
    GDT.0.load();
    unsafe {
        CS::set_reg(GDT.1.code_selector);
        load_tss(GDT.1.tss_selector);
    }
}

// ── Table des Interruptions (IDT) ─────────────────────────────────────────────

lazy_static! {
    static ref IDT: InterruptDescriptorTable = {
        let mut idt = InterruptDescriptorTable::new();
        
        // On branche l'exception n°3 (Breakpoint) sur notre fonction
        idt.breakpoint.set_handler_fn(breakpoint_handler);

        unsafe {
            idt.double_fault.set_handler_fn(double_fault_handler)
                .set_stack_index(DOUBLE_FAULT_IST_INDEX);
        }

        idt[32].set_handler_fn(timer_handler);    // L'horloge matérielle
        idt[33].set_handler_fn(keyboard_handler); // Le clavier
        
        idt
    };
}

pub fn init_idt() {
    // On dit au processeur : "Voici le manuel, utilise-le !"
    IDT.load();
}

extern "x86-interrupt" fn double_fault_handler(
    stack_frame: InterruptStackFrame, _error_code: u64,
) -> ! {
    // Si on arrive ici, c'est que la situation est critique. 
    // On panique proprement au lieu de laisser le PC redémarrer.
    panic!("EXCEPTION: DOUBLE FAULT\n{:#?}", stack_frame);
}

// On ignore silencieusement l'horloge, sinon elle va saturer l'écran
extern "x86-interrupt" fn timer_handler(_stack_frame: InterruptStackFrame) {
    unsafe { PICS.lock().notify_end_of_interrupt(32); }
}

extern "x86-interrupt" fn keyboard_handler(_stack_frame: InterruptStackFrame) {
    use x86_64::instructions::port::Port;
    use pc_keyboard::KeyCode; // <-- N'oublie pas cet import s'il manque !

    let mut port = Port::new(0x60);
    let scancode: u8 = unsafe { port.read() };

    let mut keyboard = KEYBOARD.lock();
    if let Ok(Some(key_event)) = keyboard.add_byte(scancode) {
        if let Some(key) = keyboard.process_keyevent(key_event) {
            match key {
                DecodedKey::Unicode(character) => {
                    // Certains claviers envoient Backspace et Enter en Unicode
                    if character == '\u{8}' { 
                        let mut buf = CMD_BUFFER.lock();
                        if buf.pop().is_some() { kbackspace!(); }
                    } else if character == '\n' || character == '\r' {
                        execute_command();
                    } else {
                        CMD_BUFFER.lock().push(character);
                        kprint!("{}", character);
                    }
                },
                DecodedKey::RawKey(key) => {
                    match key {
                        // Gestion explicite des touches spéciales
                        KeyCode::Backspace => {
                            let mut buf = CMD_BUFFER.lock();
                            // S'il y a une lettre à effacer en mémoire, on l'efface à l'écran
                            if buf.pop().is_some() {
                                kbackspace!();
                            }
                        },
                        KeyCode::Return => execute_command(),
                        // Le "_ => {}" est magique : il ignore LShift, CapsLock, Flèches...
                        _ => {} 
                    }
                }
            }
        }
    }

    unsafe { PICS.lock().notify_end_of_interrupt(33); }
}

// ── Gestionnaire de Breakpoint ────────────────────────────────────────────────

// Remarque le "x86-interrupt" : c'est notre fameuse fonction spéciale d'urgence !
extern "x86-interrupt" fn breakpoint_handler(stack_frame: InterruptStackFrame) {
    // On affiche l'erreur en rouge
    kset_color!(Color::White, Color::Red);
    kprintln!("EXCEPTION: BREAKPOINT");
    
    // On affiche l'état du processeur au moment du crash (en gris)
    kset_color!(Color::LightGray, Color::Black);
    kprintln!("{:#?}", stack_frame);
}

// ── Allocateur de Mémoire (Le Tas) ────────────────────────────────────────────

// On déclare notre allocateur global pour que Rust sache à qui s'adresser
#[global_allocator]
static ALLOCATOR: LockedHeap = LockedHeap::empty();

pub fn init_heap() {
    // On réserve 100 Ko de mémoire physique
    const HEAP_SIZE: usize = 100 * 1024;
    static mut HEAP: [u8; HEAP_SIZE] = [0; HEAP_SIZE];

    unsafe {
        // On utilise la fameuse syntaxe &raw mut pour respecter le Rust 2024 !
        let heap_start = &raw mut HEAP as *mut u8;
        
        // On donne ce gros bloc de 100 Ko à notre allocateur
        ALLOCATOR.lock().init(heap_start, HEAP_SIZE);
    }
}

// ── Le Shell ──────────────────────────────────────────────────────────────────

lazy_static! {
    // Notre mémoire dynamique qui retiendra la ligne en cours !
    pub static ref CMD_BUFFER: Spinlock<String> = Spinlock::new(String::new());
}

fn execute_command() {
    kprintln!(); // On passe à la ligne proprement
    
    let mut buffer = CMD_BUFFER.lock();
    let cmd = buffer.trim(); // On enlève les espaces en trop
    
    match cmd {
        "help" => {
            kset_color!(Color::LightCyan, Color::Black);
            kprintln!("Commandes disponibles :");
            kprintln!("- help  : affiche ce message");
            kprintln!("- clear : efface l'ecran");
            kprintln!("- ping  : repond pong !");
        },
        "clear" => {
            // Pour faire simple, on saute 25 lignes
            for _ in 0..25 { kprintln!(); }
        },
        "ping" => {
            kset_color!(Color::LightGreen, Color::Black);
            kprintln!("pong !");
        },
        "" => {}, // Si on fait juste Entrée dans le vide, on ne fait rien
        _ => {
            kset_color!(Color::LightRed, Color::Black);
            kprintln!("Commande inconnue : '{}'", cmd);
        }
    }
    
    // On remet la couleur par défaut et on affiche l'invite de commande
    kset_color!(Color::White, Color::Black);
    kprint!("> ");
    
    // On vide la mémoire pour la prochaine phrase
    buffer.clear();
}

// ── Point d'entrée ────────────────────────────────────────────────────────────

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    init_writer();
    for _ in 0..25 { kprintln!(); }

    kset_color!(Color::Yellow, Color::Black);
    kprintln!("=== MON_OS v0.6 (Heap Edition) ===");
    kprintln!();
    
    init_gdt();
    init_idt();
    unsafe { PICS.lock().initialize() };
    x86_64::instructions::interrupts::enable();

    // 1. On allume l'allocateur de mémoire
    init_heap();
    
    kset_color!(Color::LightGreen, Color::Black);
    kprintln!("[OK] Tas memoire de 100 Ko initialise.");
    kprintln!();

    // 2. ON TESTE LA MAGIE !
    kset_color!(Color::LightCyan, Color::Black);
    
    // Test 1 : Le Box (Pointeur intelligent)
    let valeur_sur_le_tas = Box::new(42);
    kprintln!("Test Box    : contient la valeur {}", valeur_sur_le_tas);

    // Test 2 : Le Vecteur dynamique
    let mut nombres = vec![1, 2, 3];
    nombres.push(4); // L'OS doit allouer de la place pour le 4 en temps réel !
    kprintln!("Test Vec    : {:?}", nombres);

    // Test 3 : La String dynamique
    let texte = "L'allocation dynamique fonctionne !".to_string();
    kprintln!("Test String : {}", texte);

    kset_color!(Color::White, Color::Black);
    kprintln!("\n[OK] Systeme pret. Tapez sur votre clavier !");

    kprint!("> ");

    loop {}
}

// ── Panic handler ─────────────────────────────────────────────────────────────
//
// On n'utilise PAS kprintln! ici : si le panic survient avant init_writer(),
// le Writer est None et on n'afficherait rien. On écrit directement en VGA.

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    let vga = 0xb8000 as *mut u8;
    let msg = b"!!! KERNEL PANIC !!!";
    for (i, &byte) in msg.iter().enumerate() {
        unsafe {
            *vga.add(i * 2)     = byte;
            *vga.add(i * 2 + 1) = 0x4F; // blanc sur fond rouge
        }
    }
    loop {}
}